//! SQLite WAL database handle with statically linked `sqlite-vec` support.

use std::{
    path::Path,
    sync::{Arc, Once},
};

use parking_lot::{Mutex, MutexGuard};
use rusqlite::Connection;

pub mod memory;
mod schema;
pub mod session;

pub use memory::{MemoryRecord, NewMemory, UpdateMemory};
pub use session::{
    CompartmentRow, NewCompartment, ParagraphRow, PendingDreamSession, SessionFactRow,
    StaleSignalRow,
};

static INIT_SQLITE_VEC: Once = Once::new();

fn ensure_sqlite_vec_registered() {
    INIT_SQLITE_VEC.call_once(|| unsafe {
        type AutoExt = unsafe extern "C" fn(
            *mut rusqlite::ffi::sqlite3,
            *mut *mut std::ffi::c_char,
            *const rusqlite::ffi::sqlite3_api_routines,
        ) -> std::ffi::c_int;
        let init: AutoExt = std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
        rusqlite::ffi::sqlite3_auto_extension(Some(init));
    });
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        ensure_sqlite_vec_registered();

        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)?;
        configure(&conn)?;
        schema::migrate(&conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        ensure_sqlite_vec_registered();

        let conn = Connection::open_in_memory()?;
        configure(&conn)?;
        schema::migrate(&conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Initializes or reconciles `memories_vec` for the configured embedding
    /// model and dimension.
    pub fn ensure_vec_index(&self, model: &str, dimensions: usize) -> anyhow::Result<()> {
        let conn = self.lock();
        schema::ensure_vec_table(&conn, model, dimensions)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock()
    }
}

fn configure(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    Ok(())
}

//! Reading an MBTiles file (an SQLite database) for `--expand mbtiles`: the standard
//! `tiles` table or view and the `metadata` table, nothing else.
//!
//! The database is opened read-only and immutable, so that reading it never writes
//! beside it (no `-wal` or `-shm` files, no locks taken); a write-ahead log or rollback
//! journal left next to it could hold changes an immutable reader would not see, so
//! one that is not empty is an error rather than a silently older tileset.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use std::io;
use std::path::Path;

/// The highest zoom level taken: tile columns and rows of zoom 31 still fit a u32.
pub const MAX_ZOOM: i64 = 31;

pub struct Mbtiles {
    conn: Connection,
}

/// A metadata value: text, or a number stored as one (written as it reads in JSON).
pub enum Value {
    Text(String),
    Number(String),
}

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

fn sql(e: rusqlite::Error) -> io::Error {
    bad(e.to_string())
}

/// The `file:` URI of `path`, with the parameters that keep SQLite from writing.
fn uri(path: &Path) -> io::Result<String> {
    let abs = std::path::absolute(path)?;
    let s = abs
        .to_str()
        .ok_or_else(|| bad("the path is not UTF-8"))?
        .replace('\\', "/");
    let mut u = String::from("file://");
    // `C:/x` becomes `/C:/x`, and a UNC path `//server/x` keeps its slashes after the
    // empty authority, as SQLite reads them on Windows.
    if !s.starts_with('/') {
        u.push('/');
    }
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            u.push(char::from(b));
        } else {
            u.push_str(&format!("%{b:02X}"));
        }
    }
    u.push_str("?mode=ro&immutable=1");
    Ok(u)
}

impl Mbtiles {
    pub fn open(path: &Path) -> io::Result<Mbtiles> {
        for suffix in ["-wal", "-journal"] {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            if std::fs::metadata(&side).is_ok_and(|m| m.len() > 0) {
                return Err(bad(format!(
                    "{} is next to it and not empty: it may hold changes not yet in the \
                     database; open and close the database with sqlite3 to finish them",
                    Path::new(&side).display()
                )));
            }
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(uri(path)?, flags).map_err(sql)?;
        Ok(Mbtiles { conn })
    }

    /// The metadata table, sorted by name. Each name once, as text; values text or
    /// numbers.
    pub fn metadata(&self) -> io::Result<Vec<(String, Value)>> {
        let mut st = self
            .conn
            .prepare("SELECT name, value FROM metadata")
            .map_err(sql)?;
        let mut rows = st.query([]).map_err(sql)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(sql)? {
            let name = match r.get_ref(0).map_err(sql)? {
                ValueRef::Text(t) => std::str::from_utf8(t)
                    .map_err(|_| bad("a metadata name is not UTF-8"))?
                    .to_owned(),
                _ => return Err(bad("a metadata name is not text")),
            };
            let value = match r.get_ref(1).map_err(sql)? {
                ValueRef::Text(t) => Value::Text(
                    std::str::from_utf8(t)
                        .map_err(|_| bad(format!("metadata {name} is not UTF-8")))?
                        .to_owned(),
                ),
                ValueRef::Integer(i) => Value::Number(i.to_string()),
                ValueRef::Real(f) if f.is_finite() => Value::Number(f.to_string()),
                _ => {
                    return Err(bad(format!("metadata {name} is not text or a number")));
                }
            };
            out.push((name, value));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(w) = out.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(bad(format!("metadata {} is there more than once", w[0].0)));
        }
        Ok(out)
    }

    /// Zoom levels that have tiles, ascending.
    pub fn zooms(&self) -> io::Result<Vec<u8>> {
        let mut st = self
            .conn
            .prepare("SELECT DISTINCT zoom_level FROM tiles")
            .map_err(sql)?;
        let mut rows = st.query([]).map_err(sql)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(sql)? {
            out.push(zoom(r.get_ref(0).map_err(sql)?)?);
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Some tile that is not empty, if there is one.
    pub fn first_tile(&self) -> io::Result<Option<Vec<u8>>> {
        let mut st = self
            .conn
            .prepare("SELECT tile_data FROM tiles WHERE length(tile_data) > 0 LIMIT 1")
            .map_err(sql)?;
        let mut rows = st.query([]).map_err(sql)?;
        Ok(match rows.next().map_err(sql)? {
            Some(r) => match r.get_ref(0).map_err(sql)? {
                ValueRef::Blob(b) => Some(b.to_vec()),
                _ => return Err(bad("tile_data is not a BLOB")),
            },
            None => None,
        })
    }

    /// Calls `f` with the column and XYZ row of every tile of zoom `z` (MBTiles rows
    /// count from the bottom, TMS). Coordinates outside the zoom level are an error.
    pub fn zoom(&self, z: u8, f: &mut dyn FnMut(u32, u32) -> io::Result<()>) -> io::Result<()> {
        let mut st = self
            .conn
            .prepare_cached("SELECT tile_column, tile_row FROM tiles WHERE zoom_level = ?1")
            .map_err(sql)?;
        let mut rows = st.query([z]).map_err(sql)?;
        let n = 1i64 << z;
        while let Some(r) = rows.next().map_err(sql)? {
            let coord = |i: usize, what: &str| -> io::Result<i64> {
                match r.get_ref(i).map_err(sql)? {
                    ValueRef::Integer(v) if (0..n).contains(&v) => Ok(v),
                    ValueRef::Integer(v) => Err(bad(format!(
                        "{what} {v} of a tile of zoom level {z} is outside 0 to {}",
                        n - 1
                    ))),
                    ValueRef::Null => Err(bad(format!("a tile of zoom level {z} has no {what}"))),
                    _ => Err(bad(format!(
                        "{what} of a tile of zoom level {z} is not an integer"
                    ))),
                }
            };
            let x = coord(0, "tile_column")?;
            let row = coord(1, "tile_row")?;
            // Both are below 2^31 here.
            f(x as u32, (n - 1 - row) as u32)?;
        }
        Ok(())
    }

    /// The data of tile `z/x/y` (XYZ).
    pub fn tile(&self, z: u8, x: u32, y: u32) -> io::Result<Vec<u8>> {
        let row = (1i64 << z) - 1 - i64::from(y);
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT tile_data FROM tiles \
                 WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
            )
            .map_err(sql)?;
        let mut rows = st.query((z, x, row)).map_err(sql)?;
        let r = rows
            .next()
            .map_err(sql)?
            .ok_or_else(|| bad("listed tile not found"))?;
        match r.get_ref(0).map_err(sql)? {
            ValueRef::Blob(b) => Ok(b.to_vec()),
            ValueRef::Null => Err(bad("tile_data is NULL")),
            _ => Err(bad("tile_data is not a BLOB")),
        }
    }
}

fn zoom(v: ValueRef<'_>) -> io::Result<u8> {
    match v {
        ValueRef::Integer(z) if (0..=MAX_ZOOM).contains(&z) => Ok(z as u8),
        ValueRef::Integer(z) => Err(bad(format!("zoom_level {z} is outside 0 to {MAX_ZOOM}"))),
        ValueRef::Null => Err(bad("a tile has no zoom_level")),
        _ => Err(bad("a zoom_level is not an integer")),
    }
}

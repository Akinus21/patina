//! Read-only access to Corten's SQLite database.
//!
//! Patina is the front end; Corten is the backend. All mutations go
//! through the `corten` CLI (see backend.rs) so the backend's own
//! bookkeeping (content hashes, sync log) stays authoritative. Reads
//! go straight to SQLite: the tag tree and file lists must be fast,
//! and a read-only handle can never corrupt backend state.

use rusqlite::{Connection, OpenFlags};
use std::path::PathBuf;

pub fn db_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CORTEN_DB_PATH") {
        return PathBuf::from(p);
    }
    let mut path = dirs_home();
    path.push(".local");
    path.push("share");
    path.push("corten");
    path.push("corten.db");
    path
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn open_ro() -> Result<Connection, String> {
    let path = db_path();
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open Corten database at {}: {}", path.display(), e))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    Ok(conn)
}

/// All tags as (id, name, description), ordered by name.
pub fn all_tags(conn: &Connection) -> Result<Vec<(i64, String, String)>, String> {
    let mut stmt = conn
        .prepare("SELECT id, name, description FROM tags ORDER BY name")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Files carrying `tag` or any tag below it in the hierarchy
/// (`school` shows files tagged `school`, `school/art`, ...), which
/// is the same expansion Corten's own query engine applies. With no
/// tag, every tagged file.
pub fn files_for_tag(conn: &Connection, tag: Option<&str>) -> Result<Vec<String>, String> {
    let paths = match tag {
        None => {
            let mut stmt = conn
                .prepare("SELECT DISTINCT file_path FROM file_tags ORDER BY file_path")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            out
        }
        Some(tag) => {
            let escaped = tag
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pattern = format!("{}/%", escaped);
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT ft.file_path FROM file_tags ft \
                     JOIN tags t ON t.id = ft.tag_id \
                     WHERE t.name = ?1 OR t.name LIKE ?2 ESCAPE '\\' \
                     ORDER BY ft.file_path",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![tag, pattern], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            out
        }
    };
    Ok(paths)
}

/// Every tagged file located under `dir`, recursively: the folder
/// view Patina shows when it is handed a directory (e.g. as the
/// default inode/directory handler). Paths in the DB are canonical
/// (`/var/home/...`), and callers pass the canonical directory.
pub fn files_under_dir(conn: &Connection, dir: &str) -> Result<Vec<String>, String> {
    let dir = dir.trim_end_matches('/');
    let escaped = dir
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("{}/%", escaped);
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT file_path FROM file_tags \
             WHERE file_path LIKE ?1 ESCAPE '\\' \
             ORDER BY file_path",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![pattern], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Every tagged file with all of its tag names: (path, tags),
/// paths and tags both ordered by name. One JOIN over the whole
/// corpus — the main window's search matches client-side over this
/// (see search.rs), which keeps matching instant and lets it rank.
pub fn all_files_with_tags(conn: &Connection) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT ft.file_path, t.name FROM file_tags ft \
             JOIN tags t ON t.id = ft.tag_id \
             ORDER BY ft.file_path, t.name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for r in rows {
        let (path, tag) = r.map_err(|e| e.to_string())?;
        match out.last_mut() {
            Some((p, tags)) if *p == path => tags.push(tag),
            _ => out.push((path, vec![tag])),
        }
    }
    Ok(out)
}

/// All tag names attached to one file.
pub fn tags_for_file(conn: &Connection, file_path: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT t.name FROM tags t \
             JOIN file_tags ft ON ft.tag_id = t.id \
             WHERE ft.file_path = ?1 ORDER BY t.name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![file_path], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// One node of the tag hierarchy tree. Tag names use `/` as the
/// hierarchy separator (`school/art` is a child of `school`).
#[derive(Debug, Clone)]
pub struct TagNode {
    /// Last path component, shown in the sidebar.
    pub label: String,
    /// Full tag path (`school/art`); empty for the synthetic root.
    pub full_path: String,
    pub children: Vec<TagNode>,
}

pub fn build_tree(tag_names: &[String]) -> Vec<TagNode> {
    fn insert(nodes: &mut Vec<TagNode>, parts: &[&str], parent_path: &str) {
        if parts.is_empty() {
            return;
        }
        let label = parts[0];
        let full = if parent_path.is_empty() {
            label.to_string()
        } else {
            format!("{}/{}", parent_path, label)
        };
        let idx = match nodes.iter().position(|n| n.label == label) {
            Some(i) => i,
            None => {
                nodes.push(TagNode {
                    label: label.to_string(),
                    full_path: full.clone(),
                    children: Vec::new(),
                });
                nodes.len() - 1
            }
        };
        insert(&mut nodes[idx].children, &parts[1..], &full);
    }

    let mut roots: Vec<TagNode> = Vec::new();
    for name in tag_names {
        let parts: Vec<&str> = name.split('/').collect();
        insert(&mut roots, &parts, "");
    }
    roots
}

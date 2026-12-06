//! patina-portal — an xdg-desktop-portal FileChooser backend whose
//! primary view is the Corten tagged filesystem.
//!
//! The process owns `org.freedesktop.impl.portal.desktop.patina` on
//! the session bus and exports `org.freedesktop.impl.portal.FileChooser`
//! (version 3). zbus runs on a background tokio thread; the GTK
//! chooser windows live on the main thread. The two sides are bridged
//! with `glib::idle_add_once` (D-Bus → UI job) and a tokio oneshot
//! (UI result → D-Bus reply).
//!
//! Chooser modes:
//! - Tags (default): browse Corten tags like Patina's main window and
//!   pick tagged files. Saving means choosing a tag + a file name:
//!   an existing file of that name in the tag is returned as-is,
//!   otherwise an empty file is created in ~/Documents and tagged in.
//! - Files: plain filesystem browsing (needed for untagged files and
//!   precise locations). Directory-mode requests always land here.

use gtk::prelude::*;
use gtk::subclass::prelude::ObjectSubclassExt;
use gtk::{gio, glib};
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Corten data layer (copied from Patina's db.rs/backend.rs — the portal
// binary is deliberately self-contained; reads are read-only SQLite,
// mutations go through the corten CLI so backend bookkeeping rules).
// ---------------------------------------------------------------------------

fn corten_db_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CORTEN_DB_PATH") {
        return PathBuf::from(p);
    }
    let mut path = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    path.push(".local");
    path.push("share");
    path.push("corten");
    path.push("corten.db");
    path
}

fn db_open_ro() -> Result<rusqlite::Connection, String> {
    let path = corten_db_path();
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open Corten database at {}: {}", path.display(), e))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    Ok(conn)
}

/// All tag names, ordered.
fn db_all_tag_names(conn: &rusqlite::Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM tags ORDER BY name")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Files carrying `tag` or any tag below it; None = every tagged file.
fn db_files_for_tag(conn: &rusqlite::Connection, tag: Option<&str>) -> Result<Vec<String>, String> {
    match tag {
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
            Ok(out)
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
            let rows = stmt.query_map(rusqlite::params![tag, pattern], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            Ok(out)
        }
    }
}

/// One node of the tag hierarchy tree (`school/art` nests under
/// `school`).
#[derive(Debug, Clone)]
pub struct TagNode {
    pub label: String,
    pub full_path: String,
    pub children: Vec<TagNode>,
}

fn build_tree(tag_names: &[String]) -> Vec<TagNode> {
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

fn corten_bin() -> PathBuf {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let candidate = PathBuf::from(dir).join("corten");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let brew = PathBuf::from("/home/linuxbrew/.linuxbrew/bin/corten");
    if brew.is_file() {
        return brew;
    }
    PathBuf::from("corten")
}

fn corten_run(args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(corten_bin())
        .args(args)
        .output()
        .map_err(|e| format!("failed to run corten: {}", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Err(if msg.is_empty() {
            format!("corten {} failed", args.join(" "))
        } else {
            msg
        })
    }
}

fn corten_tag_file(file_path: &str, tag: &str) -> Result<(), String> {
    corten_run(&["tag", file_path, tag]).map(|_| ())
}

/// Boolean tag query through Corten's own query engine.
fn corten_query_files(query: &str) -> Result<Vec<String>, String> {
    let out = corten_run(&["files", query])?;
    let mut files = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("No files")
            || line.starts_with("Listing")
            || line.starts_with("corten ")
            || line.contains("starting up")
        {
            continue;
        }
        files.push(line.to_string());
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// GObject models
// ---------------------------------------------------------------------------

mod tag_object {
    use super::*;
    use gtk::subclass::prelude::*;

    #[derive(Default)]
    pub struct TagObject {
        pub label: RefCell<String>,
        pub full_path: RefCell<String>,
        pub is_all: Cell<bool>,
        pub depth: Cell<u32>,
        pub children: RefCell<Vec<super::TagObject>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TagObject {
        const NAME: &'static str = "PatinaPortalTagObject";
        type Type = super::TagObject;
        type ParentType = glib::Object;
    }
    impl ObjectImpl for TagObject {}
}

glib::wrapper! {
    pub struct TagObject(ObjectSubclass<tag_object::TagObject>);
}

impl TagObject {
    pub fn new(label: &str, full_path: &str, is_all: bool, depth: u32, children: Vec<TagObject>) -> Self {
        let obj: Self = glib::Object::new();
        let imp = tag_object::TagObject::from_obj(&obj);
        *imp.label.borrow_mut() = label.to_string();
        *imp.full_path.borrow_mut() = full_path.to_string();
        imp.is_all.set(is_all);
        imp.depth.set(depth);
        *imp.children.borrow_mut() = children;
        obj
    }
    pub fn label(&self) -> String {
        tag_object::TagObject::from_obj(self).label.borrow().clone()
    }
    pub fn full_path(&self) -> String {
        tag_object::TagObject::from_obj(self).full_path.borrow().clone()
    }
    pub fn is_all(&self) -> bool {
        tag_object::TagObject::from_obj(self).is_all.get()
    }
    pub fn depth(&self) -> u32 {
        tag_object::TagObject::from_obj(self).depth.get()
    }
    pub fn children(&self) -> Vec<TagObject> {
        tag_object::TagObject::from_obj(self).children.borrow().clone()
    }
}

mod file_object {
    use super::*;
    use gtk::subclass::prelude::*;

    #[derive(Default)]
    pub struct FileObject {
        pub name: RefCell<String>,
        pub path: RefCell<String>,
        /// Bytes: -1 = not stat'ed yet, -2 = missing, -4 = directory
        /// (no meaningful size). Anything else is final.
        pub size: Cell<i64>,
        /// mtime as unix seconds; 0 = unknown.
        pub modified: Cell<i64>,
        pub is_dir: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileObject {
        const NAME: &'static str = "PatinaPortalFileObject";
        type Type = super::FileObject;
        type ParentType = glib::Object;
    }
    impl ObjectImpl for FileObject {}
}

glib::wrapper! {
    pub struct FileObject(ObjectSubclass<file_object::FileObject>);
}

impl FileObject {
    /// A tagged file: metadata is stat'ed lazily on first display.
    pub fn new(path: &str) -> Self {
        let obj: Self = glib::Object::new();
        let imp = file_object::FileObject::from_obj(&obj);
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        *imp.name.borrow_mut() = name;
        *imp.path.borrow_mut() = path.to_string();
        imp.size.set(-1);
        obj
    }

    /// A filesystem entry whose metadata GIO already provided.
    pub fn new_fs(path: &Path, is_dir: bool, size: i64, modified: i64) -> Self {
        let obj: Self = glib::Object::new();
        let imp = file_object::FileObject::from_obj(&obj);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        *imp.name.borrow_mut() = name;
        *imp.path.borrow_mut() = path.to_string_lossy().to_string();
        imp.is_dir.set(is_dir);
        imp.size.set(if is_dir { -4 } else { size });
        imp.modified.set(modified);
        obj
    }

    pub fn name(&self) -> String {
        file_object::FileObject::from_obj(self).name.borrow().clone()
    }
    pub fn path(&self) -> String {
        file_object::FileObject::from_obj(self).path.borrow().clone()
    }
    pub fn is_dir(&self) -> bool {
        file_object::FileObject::from_obj(self).is_dir.get()
    }
    pub fn ensure_stat(&self) {
        let imp = file_object::FileObject::from_obj(self);
        if imp.size.get() != -1 {
            return;
        }
        match std::fs::metadata(imp.path.borrow().as_str()) {
            Ok(m) => {
                imp.size.set(m.len() as i64);
                let mt = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                imp.modified.set(mt);
            }
            Err(_) => {
                imp.size.set(-2);
                imp.modified.set(0);
            }
        }
    }
    pub fn is_missing(&self) -> bool {
        file_object::FileObject::from_obj(self).size.get() == -2
    }
    pub fn size(&self) -> i64 {
        file_object::FileObject::from_obj(self).size.get()
    }
    pub fn modified(&self) -> i64 {
        file_object::FileObject::from_obj(self).modified.get()
    }
}

// ---------------------------------------------------------------------------
// File icons (copied from Patina: the host GtkIconTheme cannot be
// trusted for mimetype icons on this system, so icon files are found
// on disk directly, with the GIO themed icon as fallback).
// ---------------------------------------------------------------------------

fn icon_names_for(path: &Path) -> &'static [&'static str] {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => &["application-pdf", "x-office-document"],
        "doc" | "docx" | "odt" | "rtf" | "xfdl" | "pages" | "wpd" => &["x-office-document"],
        "xls" | "xlsx" | "ods" | "csv" | "numbers" => &["x-office-spreadsheet"],
        "ppt" | "pptx" | "odp" | "key" => &["x-office-presentation"],
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
        | "avif" | "heic" => &["image-x-generic"],
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "mpg" | "mpeg" | "m4v" | "wmv" => {
            &["video-x-generic"]
        }
        "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "opus" | "aac" => &["audio-x-generic"],
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "tgz" | "jar" => {
            &["package-x-generic"]
        }
        "html" | "htm" => &["text-html", "text-x-generic"],
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "c" | "h" | "cpp" | "hpp" | "java" | "go"
        | "rb" | "php" | "sh" | "bash" | "zsh" | "json" | "toml" | "yaml" | "yml" | "xml"
        | "css" | "sql" | "lua" | "pl" | "r" => &["text-x-script", "text-x-generic"],
        "ttf" | "otf" | "woff" | "woff2" => &["font-x-generic"],
        "exe" | "msi" | "dmg" | "iso" | "img" | "bin" | "run" | "appimage" | "deb" | "rpm" => {
            &["application-x-executable", "application-x-generic"]
        }
        _ => &["application-x-generic", "text-x-generic"],
    }
}

thread_local! {
    static ICON_CACHE: RefCell<HashMap<&'static str, Option<gtk::gdk::Texture>>> =
        RefCell::new(HashMap::new());
}

fn icon_texture(name: &'static str, display: &gtk::gdk::Display) -> Option<gtk::gdk::Texture> {
    if let Some(hit) = ICON_CACHE.with(|c| c.borrow().get(name).cloned()) {
        return hit;
    }
    let theme = gtk::IconTheme::for_display(display);
    let mut themes: Vec<String> = Vec::new();
    if let Some(t) = gtk::Settings::for_display(display).gtk_icon_theme_name() {
        themes.push(t.to_string());
    }
    for extra in ["Adwaita", "hicolor"] {
        if !themes.iter().any(|t| t == extra) {
            themes.push(extra.to_string());
        }
    }
    let subdirs = [
        "scalable/mimetypes",
        "scalable/places",
        "scalable/apps",
        "48x48/mimetypes",
        "32x32/mimetypes",
        "16x16/mimetypes",
    ];
    let mut found: Option<PathBuf> = None;
    'outer: for base in theme.search_path() {
        for theme_name in &themes {
            for sub in subdirs {
                for ext in ["svg", "png"] {
                    let p = base.join(theme_name).join(sub).join(format!("{name}.{ext}"));
                    if p.is_file() {
                        found = Some(p);
                        break 'outer;
                    }
                }
            }
        }
    }
    let texture = found.and_then(|p| {
        gtk::gdk_pixbuf::Pixbuf::from_file_at_size(p, 96, 96)
            .ok()
            .map(|pb| gtk::gdk::Texture::for_pixbuf(&pb))
    });
    ICON_CACHE.with(|c| c.borrow_mut().insert(name, texture.clone()));
    texture
}

fn paint_file_icon(image: &gtk::Image, path: &Path) {
    for name in icon_names_for(path) {
        if let Some(tex) = icon_texture(name, &image.display()) {
            image.set_paintable(Some(&tex));
            return;
        }
    }
    let gfile = gio::File::for_path(path);
    match gfile.query_info(
        "standard::icon",
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    ) {
        Ok(info) => {
            if let Some(icon) = info.icon() {
                image.set_from_gicon(&icon);
            }
        }
        Err(_) => image.set_icon_name(Some("text-x-generic-symbolic")),
    }
}

fn type_label(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "PDF document",
        "doc" | "docx" | "odt" | "rtf" | "xfdl" | "pages" | "wpd" => "Document",
        "xls" | "xlsx" | "ods" | "csv" | "numbers" => "Spreadsheet",
        "ppt" | "pptx" | "odp" | "key" => "Presentation",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
        | "avif" | "heic" => "Image",
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "mpg" | "mpeg" | "m4v" | "wmv" => "Video",
        "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "opus" | "aac" => "Audio",
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "tgz" | "jar" => "Archive",
        "html" | "htm" => "Web page",
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "c" | "h" | "cpp" | "hpp" | "java" | "go"
        | "rb" | "php" | "sh" | "bash" | "zsh" | "json" | "toml" | "yaml" | "yml" | "xml"
        | "css" | "sql" | "lua" | "pl" | "r" => "Source code",
        "ttf" | "otf" | "woff" | "woff2" => "Font",
        "exe" | "msi" | "dmg" | "iso" | "img" | "bin" | "run" | "appimage" | "deb" | "rpm" => {
            "Program"
        }
        "txt" | "md" | "rst" | "adoc" | "log" => "Text",
        _ => "File",
    }
}

/// Build a text column for the file list. `f` formats the cell from
/// the file (after ensure_stat, so size/mtime are available).
fn text_column(
    title: &str,
    align_end: bool,
    fixed_width: i32,
    f: impl Fn(&FileObject) -> String + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let label = gtk::Label::new(None);
        label.set_halign(if align_end {
            gtk::Align::End
        } else {
            gtk::Align::Start
        });
        label.set_margin_start(6);
        label.set_margin_end(6);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        item.set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let file = item
            .item()
            .and_then(|o| o.downcast::<FileObject>().ok())
            .unwrap();
        let label = item
            .child()
            .and_then(|c| c.downcast::<gtk::Label>().ok())
            .unwrap();
        file.ensure_stat();
        label.set_text(&f(&file));
        if file.is_missing() {
            label.add_css_class("dim-label");
        } else {
            label.remove_css_class("dim-label");
        }
    });
    let col = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    if fixed_width > 0 {
        col.set_fixed_width(fixed_width);
    }
    col.set_resizable(true);
    col
}

/// Case-sensitive shell-style glob (`*`, `?`) used for portal filter
/// rules of kind 0.
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_at(&p, &t)
}

fn glob_match_at(p: &[char], t: &[char]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    match p[0] {
        '*' => {
            for i in 0..=t.len() {
                if glob_match_at(&p[1..], &t[i..]) {
                    return true;
                }
            }
            false
        }
        '?' => !t.is_empty() && glob_match_at(&p[1..], &t[1..]),
        c => !t.is_empty() && t[0] == c && glob_match_at(&p[1..], &t[1..]),
    }
}

// ---------------------------------------------------------------------------
// Portal types and option parsing
// ---------------------------------------------------------------------------

use zbus::zvariant::{OwnedValue, Value};

/// One portal filter: (name, [(kind, value)]) — D-Bus type (sa(us)).
/// kind 0 = glob pattern, 1 = mime type.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, zbus::zvariant::Type)]
struct Filter {
    name: String,
    rules: Vec<(u32, String)>,
}

impl Filter {
    fn accepts(&self, path: &Path) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.rules.iter().any(|(kind, value)| match kind {
            0 => glob_match(value, &name),
            1 => {
                let (ct, _) = gio::content_type_guess(Some(path), None::<&[u8]>);
                ct.as_str() == value.as_str() || gio::content_type_is_a(ct.as_str(), value)
            }
            _ => false,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ChooserKind {
    Open,
    Save,
    SaveFiles,
}

#[derive(Debug, Clone)]
struct ChooserOptions {
    multiple: bool,
    directory: bool,
    accept_label: Option<String>,
    current_name: Option<String>,
    current_folder: Option<PathBuf>,
    current_file: Option<PathBuf>,
    filters: Vec<Filter>,
    current_filter: Option<Filter>,
    files: Vec<String>,
}

enum Outcome {
    Success {
        uris: Vec<String>,
        current_filter: Option<Filter>,
    },
    Cancelled,
    Error(String),
}

fn opt_bool(opts: &HashMap<String, OwnedValue>, key: &str) -> bool {
    match opts.get(key).map(|v| &**v) {
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}

fn opt_str(opts: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match opts.get(key).map(|v| &**v) {
        Some(Value::Str(s)) => Some(s.to_string()),
        _ => None,
    }
}

/// An `ay` option: path bytes, usually NUL-terminated.
fn opt_bytes_path(opts: &HashMap<String, OwnedValue>, key: &str) -> Option<PathBuf> {
    let bytes = bytes_of(opts.get(key).map(|v| &**v)?)?;
    let trimmed: Vec<u8> = bytes.into_iter().take_while(|b| *b != 0).collect();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&trimmed).to_string()))
}

fn bytes_of(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr.iter() {
                match item {
                    Value::U8(b) => out.push(*b),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn parse_filter_value(v: &Value) -> Option<Filter> {
    let Value::Structure(s) = v else { return None };
    let fields = s.fields();
    let (Some(Value::Str(name)), Some(Value::Array(rules))) = (fields.first(), fields.get(1))
    else {
        return None;
    };
    let mut parsed = Vec::new();
    for rule in rules.iter() {
        let Value::Structure(rs) = rule else { continue };
        let rf = rs.fields();
        if let (Some(Value::U32(kind)), Some(Value::Str(value))) = (rf.first(), rf.get(1)) {
            parsed.push((*kind, value.to_string()));
        }
    }
    Some(Filter {
        name: name.to_string(),
        rules: parsed,
    })
}

fn parse_options(opts: &HashMap<String, OwnedValue>) -> ChooserOptions {
    let filters = match opts.get("filters").map(|v| &**v) {
        Some(Value::Array(arr)) => arr.iter().filter_map(parse_filter_value).collect(),
        _ => Vec::new(),
    };
    let current_filter = opts
        .get("current_filter")
        .and_then(|v| parse_filter_value(v));
    let files = match opts.get("files").map(|v| &**v) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| match item {
                Value::Array(_) => {
                    let bytes = bytes_of(item)?;
                    let trimmed: Vec<u8> = bytes.into_iter().take_while(|b| *b != 0).collect();
                    Some(String::from_utf8_lossy(&trimmed).to_string())
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    ChooserOptions {
        multiple: opt_bool(opts, "multiple"),
        directory: opt_bool(opts, "directory"),
        accept_label: opt_str(opts, "accept_label"),
        current_name: opt_str(opts, "current_name"),
        current_folder: opt_bytes_path(opts, "current_folder"),
        current_file: opt_bytes_path(opts, "current_file"),
        filters,
        current_filter,
        files,
    }
}

// ---------------------------------------------------------------------------
// D-Bus side (tokio thread)
// ---------------------------------------------------------------------------

/// Shared per-request state. The frontend may call Close() on our
/// Request object at any time; that posts a window close to the UI
/// thread, and the window's normal cancel path answers the pending
/// FileChooser call with response 1.
struct RequestState {
    handle: String,
}

impl RequestState {
    fn request_close(&self) {
        eprintln!("patina-portal: Request.Close for {}", self.handle);
        let handle = self.handle.clone();
        glib::idle_add_once(move || close_chooser_window(&handle));
    }
}

struct RequestIface {
    state: Arc<RequestState>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestIface {
    async fn close(&self) {
        self.state.request_close();
    }
}

struct ChooserJob {
    handle: String,
    kind: ChooserKind,
    title: String,
    options: ChooserOptions,
    respond: tokio::sync::oneshot::Sender<Outcome>,
}

struct FileChooserBackend;

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooserBackend {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    async fn open_file(
        &self,
        handle: zbus::zvariant::ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> (u32, HashMap<String, Value<'static>>) {
        self.dispatch(ChooserKind::Open, handle, title, &options, conn)
            .await
    }

    async fn save_file(
        &self,
        handle: zbus::zvariant::ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> (u32, HashMap<String, Value<'static>>) {
        self.dispatch(ChooserKind::Save, handle, title, &options, conn)
            .await
    }

    async fn save_files(
        &self,
        handle: zbus::zvariant::ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> (u32, HashMap<String, Value<'static>>) {
        self.dispatch(ChooserKind::SaveFiles, handle, title, &options, conn)
            .await
    }
}

impl FileChooserBackend {
    async fn dispatch(
        &self,
        kind: ChooserKind,
        handle: zbus::zvariant::ObjectPath<'_>,
        title: &str,
        options: &HashMap<String, OwnedValue>,
        conn: &zbus::Connection,
    ) -> (u32, HashMap<String, Value<'static>>) {
        let handle_owned = handle.to_owned();
        let state = Arc::new(RequestState {
            handle: handle_owned.to_string(),
        });
        let request = RequestIface {
            state: state.clone(),
        };
        if let Err(e) = conn.object_server().at(&handle_owned, request).await {
            eprintln!("patina-portal: cannot export Request at {handle_owned}: {e}");
        }
        eprintln!("patina-portal: dispatch {handle_owned}: request exported, posting UI job");

        let (tx, rx) = tokio::sync::oneshot::channel();
        let job = ChooserJob {
            handle: handle_owned.to_string(),
            kind,
            title: title.to_string(),
            options: parse_options(options),
            respond: tx,
        };
        glib::idle_add_once(move || show_chooser(job));

        let outcome = rx.await;
        eprintln!(
            "patina-portal: dispatch {handle_owned}: outcome received: {}",
            match &outcome {
                Ok(Outcome::Success { .. }) => "success",
                Ok(Outcome::Cancelled) => "cancelled",
                Ok(Outcome::Error(_)) => "error",
                Err(_) => "channel dropped",
            }
        );
        // Unregister the Request object from a separate task on the
        // connection executor: doing it inline here keeps the method
        // reply waiting on the object server, and tokio::spawn panics
        // because zbus method handlers do not run inside a Tokio
        // runtime context.
        {
            let conn_for_task = conn.clone();
            let handle_for_remove = handle_owned.clone();
            conn.executor()
                .spawn(
                    async move {
                        match conn_for_task
                            .object_server()
                            .remove::<RequestIface, _>(&handle_for_remove)
                            .await
                        {
                            Ok(true) => {
                                eprintln!("patina-portal: removed Request at {handle_for_remove}")
                            }
                            Ok(false) => eprintln!(
                                "patina-portal: no Request to remove at {handle_for_remove}"
                            ),
                            Err(e) => eprintln!(
                                "patina-portal: cannot remove Request at {handle_for_remove}: {e}"
                            ),
                        }
                    },
                    "patina-remove-request",
                )
                .detach();
        }

        match outcome {
            Ok(Outcome::Success {
                uris,
                current_filter,
            }) => {
                let mut results: HashMap<String, Value<'static>> = HashMap::new();
                results.insert("uris".to_string(), Value::new(uris));
                if let Some(f) = current_filter {
                    // (sa(us)) — serialize the filter as a plain tuple,
                    // whose D-Bus signature matches the Filter struct.
                    results.insert(
                        "current_filter".to_string(),
                        Value::new((f.name, f.rules)),
                    );
                }
                (0, results)
            }
            Ok(Outcome::Cancelled) => (1, HashMap::new()),
            Ok(Outcome::Error(e)) => {
                eprintln!("patina-portal: chooser error: {e}");
                (2, HashMap::new())
            }
            Err(e) => {
                eprintln!("patina-portal: chooser channel dropped: {e}");
                (2, HashMap::new())
            }
        }
    }
}

async fn run_backend() -> zbus::Result<()> {
    let conn = zbus::connection::Builder::session()?
        .name("org.freedesktop.impl.portal.desktop.patina")?
        .serve_at("/org/freedesktop/portal/desktop", FileChooserBackend)?
        .build()
        .await?;
    eprintln!("patina-portal: serving org.freedesktop.impl.portal.desktop.patina");
    std::future::pending::<()>().await;
    drop(conn);
    Ok(())
}

fn main() {
    std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("patina-portal: cannot build tokio runtime");
        rt.block_on(async {
            if let Err(e) = run_backend().await {
                eprintln!("patina-portal: backend failed: {e}");
            }
        });
    });

    let app = adw::Application::builder()
        .application_id("com.akinus21.PatinaPortal")
        .build();
    PORTAL_APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.connect_activate(|app| {
        // No window at startup: hold the app so it stays alive,
        // waiting for FileChooser calls to arrive over D-Bus. The
        // hold guard must be kept for the process lifetime.
        let guard = app.hold();
        APP_HOLD.with(|h| *h.borrow_mut() = Some(guard));
    });
    std::process::exit(app.run().into());
}

// ---------------------------------------------------------------------------
// Chooser UI (main thread)
// ---------------------------------------------------------------------------

thread_local! {
    static PORTAL_APP: RefCell<Option<adw::Application>> = const { RefCell::new(None) };
    static APP_HOLD: RefCell<Option<gio::ApplicationHoldGuard>> = const { RefCell::new(None) };
    /// Live chooser windows by portal request handle, so a Request
    /// Close() from the frontend can find and close its dialog.
    static CHOOSER_WINDOWS: RefCell<HashMap<String, glib::WeakRef<adw::ApplicationWindow>>> =
        RefCell::new(HashMap::new());
}

fn close_chooser_window(handle: &str) {
    let window = CHOOSER_WINDOWS.with(|w| w.borrow().get(handle).and_then(|r| r.upgrade()));
    match window {
        Some(window) => {
            eprintln!("patina-portal: closing chooser window for {handle}");
            window.close();
        }
        None => {
            eprintln!("patina-portal: no chooser window found for {handle}");
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Tags,
    Files,
}

struct ChooserUi {
    window: adw::ApplicationWindow,
    handle: String,
    kind: ChooserKind,
    options: Rc<ChooserOptions>,
    respond: RefCell<Option<tokio::sync::oneshot::Sender<Outcome>>>,
    finished: Cell<bool>,

    mode: Cell<Mode>,
    switching_mode: Cell<bool>,
    tags_btn: gtk::ToggleButton,
    files_btn: gtk::ToggleButton,
    sidebar_stack: gtk::Stack,
    entry_stack: gtk::Stack,

    tag_list: gtk::ListBox,
    tag_rows: RefCell<Vec<TagObject>>,
    expanded_tags: RefCell<HashSet<String>>,
    rebuilding_tags: Cell<bool>,

    places_list: gtk::ListBox,
    places: RefCell<Vec<gio::File>>,

    store: gio::ListStore,
    selection: gtk::MultiSelection,
    column_view: gtk::ColumnView,
    search: gtk::SearchEntry,
    location: gtk::Entry,
    up_btn: gtk::Button,
    filter_dropdown: gtk::DropDown,
    /// Parallel to the dropdown model: the filters in order, with a
    /// trailing None for "All files".
    filter_values: Rc<Vec<Option<Filter>>>,

    name_entry: gtk::Entry,
    accept_btn: gtk::Button,

    current_tag: RefCell<Option<String>>,
    searching: Cell<bool>,
    last_query: RefCell<String>,
    current_folder: RefCell<gio::File>,
}

fn default_title(kind: ChooserKind) -> &'static str {
    match kind {
        ChooserKind::Open => "Open File",
        ChooserKind::Save => "Save File",
        ChooserKind::SaveFiles => "Save Files",
    }
}

fn start_folder(options: &ChooserOptions) -> gio::File {
    if let Some(f) = &options.current_file {
        if let Some(parent) = f.parent() {
            return gio::File::for_path(parent);
        }
    }
    if let Some(f) = &options.current_folder {
        return gio::File::for_path(f);
    }
    gio::File::for_path(glib::home_dir())
}

fn show_chooser(job: ChooserJob) {
    let Some(app) = PORTAL_APP.with(|a| a.borrow().clone()) else {
        let _ = job.respond.send(Outcome::Error(
            "portal UI application not running".to_string(),
        ));
        return;
    };
    let options = Rc::new(job.options);
    let kind = job.kind;
    let directory_mode = options.directory;
    let init_mode = if directory_mode { Mode::Files } else { Mode::Tags };

    let title = if job.title.trim().is_empty() {
        default_title(kind).to_string()
    } else {
        job.title.clone()
    };
    let window = adw::ApplicationWindow::builder()
        .application(&app)
        .title(&title)
        .default_width(950)
        .default_height(620)
        .build();

    // --- header: title + Tags/Files mode switch --------------------
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&gtk::Label::new(Some(&title))));
    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    mode_box.add_css_class("linked");
    let tags_btn = gtk::ToggleButton::with_label("Tags");
    tags_btn.set_tooltip_text(Some("Browse the Corten tagged filesystem"));
    let files_btn = gtk::ToggleButton::with_label("Files");
    files_btn.set_tooltip_text(Some("Browse the filesystem"));
    files_btn.set_group(Some(&tags_btn));
    tags_btn.set_active(init_mode == Mode::Tags);
    files_btn.set_active(init_mode == Mode::Files);
    if directory_mode {
        tags_btn.set_sensitive(false);
        files_btn.set_sensitive(false);
    }
    mode_box.append(&tags_btn);
    mode_box.append(&files_btn);
    header.pack_end(&mode_box);

    // --- toolbar row: Up, search/location entries, filter ---------
    let up_btn = gtk::Button::from_icon_name("go-up-symbolic");
    up_btn.set_tooltip_text(Some("Parent Folder"));
    up_btn.set_sensitive(init_mode == Mode::Files);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Tag query, e.g. work and not archived"));
    search.set_hexpand(true);
    let location = gtk::Entry::new();
    location.set_hexpand(true);
    let entry_stack = gtk::Stack::new();
    entry_stack.add_named(&search, Some("search"));
    entry_stack.add_named(&location, Some("location"));
    entry_stack.set_hexpand(true);
    entry_stack.set_visible_child_name(if init_mode == Mode::Tags {
        "search"
    } else {
        "location"
    });

    // Filter dropdown: the request's filters in order + "All files".
    let mut filter_labels: Vec<String> = options.filters.iter().map(|f| f.name.clone()).collect();
    filter_labels.push("All files".to_string());
    let mut filter_values: Vec<Option<Filter>> =
        options.filters.iter().map(|f| Some(f.clone())).collect();
    filter_values.push(None);
    let filter_values = Rc::new(filter_values);
    let filter_model = gtk::StringList::new(&filter_labels.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    let filter_dropdown = gtk::DropDown::new(Some(filter_model), None::<gtk::PropertyExpression>);
    let preselect = match &options.current_filter {
        Some(cf) => options
            .filters
            .iter()
            .position(|f| f == cf)
            .unwrap_or(0) as u32,
        None => {
            if options.filters.is_empty() {
                filter_values.len() as u32 - 1
            } else {
                0
            }
        }
    };
    filter_dropdown.set_selected(preselect);
    filter_dropdown.set_visible(!options.filters.is_empty());
    filter_dropdown.set_tooltip_text(Some("File Filter"));

    let toolbar_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    toolbar_box.set_margin_top(6);
    toolbar_box.set_margin_bottom(6);
    toolbar_box.set_margin_start(6);
    toolbar_box.set_margin_end(6);
    toolbar_box.append(&up_btn);
    toolbar_box.append(&entry_stack);
    toolbar_box.append(&filter_dropdown);

    // --- sidebars ---------------------------------------------------
    let tag_list = gtk::ListBox::new();
    tag_list.set_selection_mode(gtk::SelectionMode::Single);
    tag_list.add_css_class("navigation-sidebar");
    let tag_scroll = gtk::ScrolledWindow::builder()
        .child(&tag_list)
        .width_request(250)
        .vexpand(true)
        .build();
    let places_list = gtk::ListBox::new();
    places_list.set_selection_mode(gtk::SelectionMode::Single);
    places_list.add_css_class("navigation-sidebar");
    let places_scroll = gtk::ScrolledWindow::builder()
        .child(&places_list)
        .width_request(250)
        .vexpand(true)
        .build();
    let sidebar_stack = gtk::Stack::new();
    sidebar_stack.add_named(&tag_scroll, Some("tags"));
    sidebar_stack.add_named(&places_scroll, Some("places"));
    sidebar_stack.set_visible_child_name(if init_mode == Mode::Tags {
        "tags"
    } else {
        "places"
    });

    // --- file list --------------------------------------------------
    let store = gio::ListStore::new::<FileObject>();
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let name_factory = gtk::SignalListItemFactory::new();
    name_factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        hbox.set_margin_start(6);
        let image = gtk::Image::new();
        image.set_pixel_size(24);
        let label = gtk::Label::new(None);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        hbox.append(&image);
        hbox.append(&label);
        item.set_child(Some(&hbox));
    });
    name_factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let file = item
            .item()
            .and_then(|o| o.downcast::<FileObject>().ok())
            .unwrap();
        let hbox = item.child().unwrap();
        let image = hbox
            .first_child()
            .and_then(|c| c.downcast::<gtk::Image>().ok())
            .unwrap();
        let label = hbox
            .last_child()
            .and_then(|c| c.downcast::<gtk::Label>().ok())
            .unwrap();
        file.ensure_stat();
        if file.is_dir() {
            image.set_icon_name(Some("folder-symbolic"));
            image.set_opacity(1.0);
        } else {
            paint_file_icon(&image, Path::new(&file.path()));
            image.set_opacity(if file.is_missing() { 0.45 } else { 1.0 });
        }
        label.set_text(&file.name());
        if file.is_missing() {
            label.add_css_class("dim-label");
        } else {
            label.remove_css_class("dim-label");
        }
    });
    let column_view = gtk::ColumnView::new(Some(selection.clone()));
    column_view.set_show_row_separators(true);
    column_view.set_show_column_separators(true);
    let name_col = gtk::ColumnViewColumn::new(Some("Name"), Some(name_factory));
    name_col.set_expand(true);
    name_col.set_resizable(true);
    column_view.append_column(&name_col);
    column_view.append_column(&text_column("Size", true, 90, |f| {
        if f.is_dir() {
            String::new()
        } else if f.size() < 0 {
            "—".to_string()
        } else {
            glib::format_size(f.size() as u64).to_string()
        }
    }));
    column_view.append_column(&text_column("Modified", false, 160, |f| {
        if f.modified() <= 0 {
            "—".to_string()
        } else {
            glib::DateTime::from_unix_local(f.modified())
                .and_then(|dt| dt.format("%Y-%m-%d %H:%M"))
                .map(|s| s.to_string())
                .unwrap_or_else(|_| "—".to_string())
        }
    }));
    column_view.append_column(&text_column("Type", false, 150, |f| {
        if f.is_dir() {
            "Folder".to_string()
        } else {
            type_label(Path::new(&f.path())).to_string()
        }
    }));
    let list_scroll = gtk::ScrolledWindow::builder()
        .child(&column_view)
        .hexpand(true)
        .vexpand(true)
        .build();

    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(&sidebar_stack));
    paned.set_end_child(Some(&list_scroll));
    paned.set_position(250);
    paned.set_resize_start_child(false);
    paned.set_shrink_start_child(false);

    let main_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    main_box.append(&toolbar_box);
    main_box.append(&paned);

    // --- bottom bar: name entry (Save) + Cancel/Accept --------------
    let name_label = gtk::Label::new(Some("Name:"));
    let name_entry = gtk::Entry::new();
    name_entry.set_hexpand(true);
    if kind == ChooserKind::Save {
        let initial = options
            .current_name
            .clone()
            .or_else(|| {
                options
                    .current_file
                    .as_ref()
                    .and_then(|f| f.file_name().map(|n| n.to_string_lossy().to_string()))
            })
            .unwrap_or_default();
        name_entry.set_text(&initial);
    }
    let name_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    name_box.append(&name_label);
    name_box.append(&name_entry);
    name_box.set_visible(kind == ChooserKind::Save);
    let cancel_btn = gtk::Button::with_label("Cancel");
    let accept_label = options.accept_label.clone().unwrap_or_else(|| {
        match kind {
            ChooserKind::Open => {
                if directory_mode {
                    "Select"
                } else {
                    "Open"
                }
            }
            _ => "Save",
        }
        .to_string()
    });
    let accept_btn = gtk::Button::with_label(&accept_label);
    accept_btn.add_css_class("suggested-action");
    let bottom_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom_box.set_margin_top(6);
    bottom_box.set_margin_bottom(6);
    bottom_box.set_margin_start(6);
    bottom_box.set_margin_end(6);
    bottom_box.append(&name_box);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    bottom_box.append(&spacer);
    bottom_box.append(&cancel_btn);
    bottom_box.append(&accept_btn);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&main_box));
    toolbar_view.add_bottom_bar(&bottom_box);
    window.set_content(Some(&toolbar_view));

    let folder = start_folder(&options);
    if let Some(path) = folder.path() {
        location.set_text(&path.to_string_lossy());
    }

    let ui = Rc::new(ChooserUi {
        window: window.clone(),
        handle: job.handle.clone(),
        kind,
        options,
        respond: RefCell::new(Some(job.respond)),
        finished: Cell::new(false),
        mode: Cell::new(init_mode),
        switching_mode: Cell::new(false),
        tags_btn: tags_btn.clone(),
        files_btn: files_btn.clone(),
        sidebar_stack: sidebar_stack.clone(),
        entry_stack: entry_stack.clone(),
        tag_list: tag_list.clone(),
        tag_rows: RefCell::new(Vec::new()),
        expanded_tags: RefCell::new(HashSet::new()),
        rebuilding_tags: Cell::new(false),
        places_list: places_list.clone(),
        places: RefCell::new(Vec::new()),
        store,
        selection: selection.clone(),
        column_view: column_view.clone(),
        search: search.clone(),
        location: location.clone(),
        up_btn: up_btn.clone(),
        filter_dropdown: filter_dropdown.clone(),
        filter_values,
        name_entry: name_entry.clone(),
        accept_btn: accept_btn.clone(),
        current_tag: RefCell::new(None),
        searching: Cell::new(false),
        last_query: RefCell::new(String::new()),
        current_folder: RefCell::new(folder),
    });

    wire_chooser_events(&ui, cancel_btn);
    rebuild_tag_sidebar(&ui);
    build_places(&ui);
    reload_list(&ui);
    update_accept(&ui);

    CHOOSER_WINDOWS.with(|w| {
        w.borrow_mut()
            .insert(ui.handle.clone(), window.downgrade());
    });
    window.present();
}

fn wire_chooser_events(ui: &Rc<ChooserUi>, cancel_btn: gtk::Button) {
    // Mode switch.
    {
        let ui2 = ui.clone();
        ui.tags_btn.connect_toggled(move |btn| {
            if btn.is_active() && !ui2.switching_mode.get() {
                set_mode(&ui2, Mode::Tags);
            }
        });
    }
    {
        let ui2 = ui.clone();
        ui.files_btn.connect_toggled(move |btn| {
            if btn.is_active() && !ui2.switching_mode.get() {
                set_mode(&ui2, Mode::Files);
            }
        });
    }

    // Tag sidebar selection.
    {
        let ui2 = ui.clone();
        ui.tag_list.connect_row_selected(move |_, row| {
            if ui2.rebuilding_tags.get() {
                return;
            }
            let Some(row) = row else { return };
            let idx = row.index();
            let tag = ui2.tag_rows.borrow().get(idx as usize).cloned();
            if let Some(tag) = tag {
                select_tag(&ui2, if tag.is_all() { None } else { Some(tag.full_path()) });
            }
        });
    }

    // Places sidebar selection → navigate (Files mode).
    {
        let ui2 = ui.clone();
        ui.places_list.connect_row_selected(move |_, row| {
            let Some(row) = row else { return };
            let place = ui2.places.borrow().get(row.index() as usize).cloned();
            if let Some(place) = place {
                navigate(&ui2, place);
            }
        });
    }

    // Double-click / Enter on a row.
    {
        let ui2 = ui.clone();
        ui.column_view.connect_activate(move |_, position| {
            row_activated(&ui2, position);
        });
    }

    // Selection changes drive the accept button.
    {
        let ui2 = ui.clone();
        ui.selection
            .connect_selection_changed(move |_, _, _| update_accept(&ui2));
    }

    // Tag search: Enter runs the boolean query; Esc clears it.
    {
        let ui2 = ui.clone();
        ui.search.connect_activate(move |entry| {
            let query = entry.text().trim().to_string();
            if query.is_empty() {
                ui2.searching.set(false);
            } else {
                ui2.searching.set(true);
                *ui2.last_query.borrow_mut() = query;
            }
            reload_tags_list(&ui2);
            update_accept(&ui2);
        });
    }
    {
        let ui2 = ui.clone();
        let key = gtk::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Escape {
                ui2.search.set_text("");
                ui2.searching.set(false);
                reload_tags_list(&ui2);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        ui.search.add_controller(key);
    }

    // Location entry (Files mode).
    {
        let ui2 = ui.clone();
        ui.location.connect_activate(move |entry| {
            location_entered(&ui2, &entry.text());
        });
    }
    {
        let ui2 = ui.clone();
        ui.up_btn.connect_clicked(move |_| {
            let parent = ui2.current_folder.borrow().parent();
            if let Some(parent) = parent {
                navigate(&ui2, parent);
            }
        });
    }

    // Filter changes reload whichever list is showing.
    {
        let ui2 = ui.clone();
        ui.filter_dropdown
            .connect_notify_local(Some("selected"), move |_, _| {
                reload_list(&ui2);
            });
    }

    // Name entry (Save) drives the accept button.
    {
        let ui2 = ui.clone();
        ui.name_entry.connect_changed(move |_| update_accept(&ui2));
    }

    {
        let ui2 = ui.clone();
        cancel_btn.connect_clicked(move |_| finish(&ui2, Outcome::Cancelled));
    }
    {
        let ui2 = ui.clone();
        ui.accept_btn.connect_clicked(move |_| do_accept(&ui2));
    }

    // Closing the window (X, or Request.Close via window.close())
    // answers as a cancellation.
    {
        let ui2 = ui.clone();
        ui.window.connect_close_request(move |_| {
            if !ui2.finished.get() {
                finish(&ui2, Outcome::Cancelled);
            }
            glib::Propagation::Proceed
        });
    }
}

fn set_mode(ui: &Rc<ChooserUi>, mode: Mode) {
    if ui.mode.get() == mode {
        return;
    }
    ui.mode.set(mode);
    ui.switching_mode.set(true);
    ui.tags_btn.set_active(mode == Mode::Tags);
    ui.files_btn.set_active(mode == Mode::Files);
    ui.switching_mode.set(false);
    ui.sidebar_stack.set_visible_child_name(match mode {
        Mode::Tags => "tags",
        Mode::Files => "places",
    });
    ui.entry_stack.set_visible_child_name(match mode {
        Mode::Tags => "search",
        Mode::Files => "location",
    });
    ui.up_btn.set_sensitive(mode == Mode::Files);
    reload_list(ui);
    update_accept(ui);
}

fn reload_list(ui: &Rc<ChooserUi>) {
    match ui.mode.get() {
        Mode::Tags => reload_tags_list(ui),
        Mode::Files => refresh_files(ui),
    }
}

fn fill(ui: &Rc<ChooserUi>, objects: Vec<FileObject>) {
    let old = ui.store.n_items();
    ui.store.splice(0, old, &objects);
}

fn active_filter(ui: &Rc<ChooserUi>) -> Option<Filter> {
    if ui.options.filters.is_empty() {
        return None;
    }
    let idx = ui.filter_dropdown.selected() as usize;
    ui.filter_values.get(idx).cloned().flatten()
}

/// The filter to report back in the results: only when the request
/// carried filters and one is actually selected.
fn result_filter(ui: &Rc<ChooserUi>) -> Option<Filter> {
    active_filter(ui)
}

// --- Tags mode ------------------------------------------------------

fn tag_object_from_node(node: &TagNode, depth: u32) -> TagObject {
    let children = node
        .children
        .iter()
        .map(|child| tag_object_from_node(child, depth + 1))
        .collect();
    TagObject::new(&node.label, &node.full_path, false, depth, children)
}

fn collect_tag_rows(expanded: &HashSet<String>) -> Vec<TagObject> {
    fn walk(tag: &TagObject, expanded: &HashSet<String>, out: &mut Vec<TagObject>) {
        out.push(tag.clone());
        if expanded.contains(&tag.full_path()) {
            for child in tag.children() {
                walk(&child, expanded, out);
            }
        }
    }
    let mut rows = vec![TagObject::new("All Files", "", true, 0, Vec::new())];
    if let Ok(conn) = db_open_ro() {
        if let Ok(names) = db_all_tag_names(&conn) {
            for node in build_tree(&names) {
                let tag = tag_object_from_node(&node, 0);
                walk(&tag, expanded, &mut rows);
            }
        }
    }
    rows
}

fn rebuild_tag_sidebar(ui: &Rc<ChooserUi>) {
    ui.rebuilding_tags.set(true);
    while let Some(child) = ui.tag_list.first_child() {
        ui.tag_list.remove(&child);
    }
    let rows = collect_tag_rows(&ui.expanded_tags.borrow());
    for tag in &rows {
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        hbox.set_height_request(36);
        hbox.set_margin_start((tag.depth() as i32) * 18 + 6);
        hbox.set_margin_end(6);
        if !tag.children().is_empty() {
            let expanded = ui.expanded_tags.borrow().contains(&tag.full_path());
            let toggle = gtk::Button::new();
            toggle.add_css_class("flat");
            toggle.set_focusable(false);
            toggle.set_valign(gtk::Align::Center);
            toggle.set_child(Some(&gtk::Image::from_icon_name(if expanded {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            })));
            let ui2 = ui.clone();
            let path = tag.full_path();
            toggle.connect_clicked(move |_| {
                {
                    let mut set = ui2.expanded_tags.borrow_mut();
                    if !set.remove(&path) {
                        set.insert(path.clone());
                    }
                }
                rebuild_tag_sidebar(&ui2);
            });
            hbox.append(&toggle);
        }
        let image = gtk::Image::from_icon_name("folder-symbolic");
        image.set_valign(gtk::Align::Center);
        let label = gtk::Label::new(Some(&tag.label()));
        label.set_halign(gtk::Align::Start);
        label.set_valign(gtk::Align::Center);
        hbox.append(&image);
        hbox.append(&label);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&hbox));
        ui.tag_list.append(&row);
    }
    let current = ui.current_tag.borrow().clone();
    let select_idx = match &current {
        None => Some(0),
        Some(path) => rows.iter().position(|t| &t.full_path() == path).map(|i| i as i32),
    };
    if let Some(idx) = select_idx {
        if let Some(row) = ui.tag_list.row_at_index(idx) {
            ui.tag_list.select_row(Some(&row));
        }
    }
    *ui.tag_rows.borrow_mut() = rows;
    ui.rebuilding_tags.set(false);
}

fn select_tag(ui: &Rc<ChooserUi>, tag: Option<String>) {
    *ui.current_tag.borrow_mut() = tag;
    ui.searching.set(false);
    reload_tags_list(ui);
    update_accept(ui);
}

fn reload_tags_list(ui: &Rc<ChooserUi>) {
    let result = if ui.searching.get() {
        corten_query_files(&ui.last_query.borrow())
    } else {
        db_open_ro().and_then(|conn| {
            db_files_for_tag(&conn, ui.current_tag.borrow().as_deref())
        })
    };
    match result {
        Ok(mut paths) => {
            if let Some(f) = active_filter(ui) {
                paths.retain(|p| f.accepts(Path::new(p)));
            }
            fill(
                ui,
                paths.iter().map(|p| FileObject::new(p)).collect(),
            );
        }
        Err(e) => {
            eprintln!("patina-portal: cannot load tagged files: {e}");
            fill(ui, Vec::new());
        }
    }
}

// --- Files mode -----------------------------------------------------

fn build_places(ui: &Rc<ChooserUi>) {
    let mut places: Vec<(String, &'static str, gio::File)> = Vec::new();
    places.push((
        "Home".to_string(),
        "user-home-symbolic",
        gio::File::for_path(glib::home_dir()),
    ));
    for (label, dir) in [
        ("Desktop", glib::UserDirectory::Desktop),
        ("Documents", glib::UserDirectory::Documents),
        ("Downloads", glib::UserDirectory::Downloads),
        ("Music", glib::UserDirectory::Music),
        ("Pictures", glib::UserDirectory::Pictures),
        ("Videos", glib::UserDirectory::Videos),
    ] {
        if let Some(path) = glib::user_special_dir(dir) {
            places.push((label.to_string(), "folder-symbolic", gio::File::for_path(path)));
        }
    }
    places.push((
        "Computer".to_string(),
        "drive-harddisk-symbolic",
        gio::File::for_path("/"),
    ));
    let mut files = Vec::new();
    for (label, icon, file) in places {
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        hbox.set_height_request(36);
        hbox.set_margin_start(6);
        hbox.set_margin_end(6);
        let image = gtk::Image::from_icon_name(icon);
        image.set_valign(gtk::Align::Center);
        let text = gtk::Label::new(Some(&label));
        text.set_halign(gtk::Align::Start);
        text.set_valign(gtk::Align::Center);
        hbox.append(&image);
        hbox.append(&text);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&hbox));
        ui.places_list.append(&row);
        files.push(file);
    }
    *ui.places.borrow_mut() = files;
}

fn navigate(ui: &Rc<ChooserUi>, folder: gio::File) {
    if let Some(path) = folder.path() {
        ui.location.set_text(&path.to_string_lossy());
    }
    *ui.current_folder.borrow_mut() = folder;
    refresh_files(ui);
    update_accept(ui);
}

fn refresh_files(ui: &Rc<ChooserUi>) {
    let folder = ui.current_folder.borrow().clone();
    let mut objects: Vec<FileObject> = Vec::new();
    let attrs = "standard::name,standard::type,standard::size,time::modified";
    if let Ok(enumerator) = folder.enumerate_children(
        attrs,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    ) {
        loop {
            match enumerator.next_file(gio::Cancellable::NONE) {
                Ok(Some(info)) => {
                    let name = info.name();
                    if name.to_string_lossy().starts_with('.') {
                        continue;
                    }
                    let child = folder.child(&name);
                    let Some(path) = child.path() else { continue };
                    let is_dir = match info.file_type() {
                        gio::FileType::Directory => true,
                        gio::FileType::SymbolicLink => child
                            .query_info(
                                "standard::type",
                                gio::FileQueryInfoFlags::NONE,
                                gio::Cancellable::NONE,
                            )
                            .map(|i| i.file_type() == gio::FileType::Directory)
                            .unwrap_or(false),
                        _ => false,
                    };
                    if ui.options.directory && !is_dir {
                        continue;
                    }
                    if !is_dir {
                        if let Some(f) = active_filter(ui) {
                            if !f.accepts(&path) {
                                continue;
                            }
                        }
                    }
                    let modified = info
                        .modification_date_time()
                        .map(|dt| dt.to_unix())
                        .unwrap_or(0);
                    objects.push(FileObject::new_fs(&path, is_dir, info.size(), modified));
                }
                _ => break,
            }
        }
    }
    objects.sort_by(|a, b| {
        b.is_dir()
            .cmp(&a.is_dir())
            .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
    });
    fill(ui, objects);
}

fn location_entered(ui: &Rc<ChooserUi>, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let file = gio::File::for_path(text);
    match file.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE) {
        gio::FileType::Directory => navigate(ui, file),
        gio::FileType::Regular => {
            if ui.kind == ChooserKind::Open && !ui.options.directory {
                finish(
                    ui,
                    Outcome::Success {
                        uris: vec![file.uri().to_string()],
                        current_filter: result_filter(ui),
                    },
                );
            } else if ui.kind == ChooserKind::Save {
                if let Some(parent) = file.parent() {
                    navigate(ui, parent);
                }
                if let Some(name) = file.basename() {
                    ui.name_entry.set_text(&name.to_string_lossy());
                }
            }
        }
        _ => {}
    }
}

// --- Selection / accept ----------------------------------------------

fn selected_files(ui: &Rc<ChooserUi>) -> Vec<FileObject> {
    let mut out = Vec::new();
    for pos in 0..ui.store.n_items() {
        if ui.selection.is_selected(pos) {
            if let Some(obj) = ui.store.item(pos) {
                if let Ok(f) = obj.downcast::<FileObject>() {
                    out.push(f);
                }
            }
        }
    }
    out
}

fn update_accept(ui: &Rc<ChooserUi>) {
    let has_selection = !selected_files(ui).is_empty();
    let name_ok = !ui.name_entry.text().trim().is_empty();
    let sensitive = match (ui.kind, ui.mode.get()) {
        (ChooserKind::Open, _) => {
            if ui.options.directory {
                true
            } else {
                has_selection
            }
        }
        (ChooserKind::Save, Mode::Tags) => ui.current_tag.borrow().is_some() && name_ok,
        (ChooserKind::Save, Mode::Files) => name_ok,
        (ChooserKind::SaveFiles, Mode::Tags) => ui.current_tag.borrow().is_some(),
        (ChooserKind::SaveFiles, Mode::Files) => true,
    };
    ui.accept_btn.set_sensitive(sensitive);
}

fn row_activated(ui: &Rc<ChooserUi>, position: u32) {
    let Some(obj) = ui.selection.item(position) else {
        return;
    };
    let Ok(file) = obj.downcast::<FileObject>() else {
        return;
    };
    match ui.mode.get() {
        Mode::Tags => {
            if ui.kind == ChooserKind::Open {
                finish(
                    ui,
                    Outcome::Success {
                        uris: vec![gio::File::for_path(file.path()).uri().to_string()],
                        current_filter: result_filter(ui),
                    },
                );
            }
        }
        Mode::Files => {
            if file.is_dir() {
                navigate(ui, gio::File::for_path(file.path()));
            } else if ui.kind == ChooserKind::Open && !ui.options.directory {
                finish(
                    ui,
                    Outcome::Success {
                        uris: vec![gio::File::for_path(file.path()).uri().to_string()],
                        current_filter: result_filter(ui),
                    },
                );
            }
        }
    }
}

fn path_uri(path: &Path) -> String {
    gio::File::for_path(path).uri().to_string()
}

/// Save into a tag: for each name, an existing file of that name in
/// the tag wins (the app overwrites it in place); otherwise create
/// an empty file in ~/Documents and tag it in.
fn save_into_tag(_ui: &Rc<ChooserUi>, tag: &str, names: &[String]) -> Result<Vec<String>, String> {
    for name in names {
        if name.trim().is_empty() || name.contains('/') {
            return Err(format!("invalid file name: {name}"));
        }
    }
    let conn = db_open_ro()?;
    let existing = db_files_for_tag(&conn, Some(tag))?;
    let docs = glib::user_special_dir(glib::UserDirectory::Documents)
        .unwrap_or_else(|| glib::home_dir().join("Documents"));
    std::fs::create_dir_all(&docs).map_err(|e| e.to_string())?;
    let mut uris = Vec::new();
    for name in names {
        if let Some(found) = existing
            .iter()
            .find(|p| Path::new(p).file_name().map(|n| n.to_string_lossy()) == Some(name.into()))
        {
            uris.push(path_uri(Path::new(found)));
            continue;
        }
        let target = docs.join(name);
        if !target.exists() {
            std::fs::File::create(&target).map_err(|e| e.to_string())?;
        }
        corten_tag_file(&target.to_string_lossy(), tag)?;
        uris.push(path_uri(&target));
    }
    Ok(uris)
}

fn do_accept(ui: &Rc<ChooserUi>) {
    match (ui.kind, ui.mode.get()) {
        (ChooserKind::Open, Mode::Tags) => {
            let selected = selected_files(ui);
            if selected.is_empty() {
                return;
            }
            let chosen: Vec<&FileObject> = if ui.options.multiple {
                selected.iter().collect()
            } else {
                selected.iter().take(1).collect()
            };
            let uris = chosen.iter().map(|f| path_uri(Path::new(&f.path()))).collect();
            finish(
                ui,
                Outcome::Success {
                    uris,
                    current_filter: result_filter(ui),
                },
            );
        }
        (ChooserKind::Open, Mode::Files) => {
            if ui.options.directory {
                let target = selected_files(ui)
                    .into_iter()
                    .find(|f| f.is_dir())
                    .map(|f| gio::File::for_path(f.path()))
                    .unwrap_or_else(|| ui.current_folder.borrow().clone());
                finish(
                    ui,
                    Outcome::Success {
                        uris: vec![target.uri().to_string()],
                        current_filter: result_filter(ui),
                    },
                );
                return;
            }
            let selected = selected_files(ui);
            if selected.len() == 1 && selected[0].is_dir() {
                navigate(ui, gio::File::for_path(selected[0].path()));
                return;
            }
            let files: Vec<&FileObject> = selected.iter().filter(|f| !f.is_dir()).collect();
            if files.is_empty() {
                return;
            }
            let chosen: Vec<&&FileObject> = if ui.options.multiple {
                files.iter().collect()
            } else {
                files.iter().take(1).collect()
            };
            let uris = chosen.iter().map(|f| path_uri(Path::new(&f.path()))).collect();
            finish(
                ui,
                Outcome::Success {
                    uris,
                    current_filter: result_filter(ui),
                },
            );
        }
        (ChooserKind::Save, Mode::Tags) => {
            let Some(tag) = ui.current_tag.borrow().clone() else {
                return;
            };
            let name = ui.name_entry.text().trim().to_string();
            if name.is_empty() {
                return;
            }
            match save_into_tag(ui, &tag, &[name]) {
                Ok(uris) => finish(
                    ui,
                    Outcome::Success {
                        uris,
                        current_filter: result_filter(ui),
                    },
                ),
                Err(e) => finish(ui, Outcome::Error(e)),
            }
        }
        (ChooserKind::Save, Mode::Files) => {
            let name = ui.name_entry.text().trim().to_string();
            if name.is_empty() || name.contains('/') {
                return;
            }
            let target = ui.current_folder.borrow().child(&name);
            if target.query_exists(gio::Cancellable::NONE) {
                confirm_overwrite(ui, target);
            } else {
                finish(
                    ui,
                    Outcome::Success {
                        uris: vec![target.uri().to_string()],
                        current_filter: result_filter(ui),
                    },
                );
            }
        }
        (ChooserKind::SaveFiles, Mode::Tags) => {
            let Some(tag) = ui.current_tag.borrow().clone() else {
                return;
            };
            let names = ui.options.files.clone();
            match save_into_tag(ui, &tag, &names) {
                Ok(uris) => finish(
                    ui,
                    Outcome::Success {
                        uris,
                        current_filter: result_filter(ui),
                    },
                ),
                Err(e) => finish(ui, Outcome::Error(e)),
            }
        }
        (ChooserKind::SaveFiles, Mode::Files) => {
            let folder = selected_files(ui)
                .into_iter()
                .find(|f| f.is_dir())
                .map(|f| gio::File::for_path(f.path()))
                .unwrap_or_else(|| ui.current_folder.borrow().clone());
            let uris = ui
                .options
                .files
                .iter()
                .map(|name| folder.child(name).uri().to_string())
                .collect();
            finish(
                ui,
                Outcome::Success {
                    uris,
                    current_filter: result_filter(ui),
                },
            );
        }
    }
}

fn confirm_overwrite(ui: &Rc<ChooserUi>, target: gio::File) {
    let name = target
        .basename()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let dialog = adw::AlertDialog::builder()
        .heading("Replace Existing File?")
        .body(format!(
            "“{name}” already exists. Replacing it will overwrite its contents."
        ))
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("replace", "Replace");
    dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("replace"));
    dialog.set_close_response("cancel");
    let ui2 = ui.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "replace" {
            finish(
                &ui2,
                Outcome::Success {
                    uris: vec![target.uri().to_string()],
                    current_filter: result_filter(&ui2),
                },
            );
        }
    });
    dialog.present(Some(&ui.window));
}

fn finish(ui: &Rc<ChooserUi>, outcome: Outcome) {
    if ui.finished.get() {
        eprintln!("patina-portal: finish for {} ignored (already finished)", ui.handle);
        return;
    }
    eprintln!("patina-portal: finish for {}: sending outcome", ui.handle);
    ui.finished.set(true);
    if let Some(tx) = ui.respond.borrow_mut().take() {
        let _ = tx.send(outcome);
    }
    CHOOSER_WINDOWS.with(|w| {
        w.borrow_mut().remove(&ui.handle);
    });
    ui.window.destroy();
}

//! Patina — a file browser whose folders are Corten tags.
//!
//! Corten is the backend (its SQLite DB for reads, its CLI for every
//! mutation); Patina is the front end. The sidebar shows the tag
//! hierarchy as a folder tree; the main pane shows the files carrying
//! the selected tag (or any tag below it), exactly as a normal file
//! browser shows a folder's contents. Dropping or saving a file into
//! a tag tags it — the file itself never moves.

mod backend;
mod db;
mod search;
mod sortutil;

use gtk::prelude::*;
use gtk::subclass::prelude::ObjectSubclassExt;
use gtk::{gio, glib};
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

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
        const NAME: &'static str = "PatinaTagObject";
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
        /// File size in bytes: -1 = not stat'ed yet, -2 = missing/error.
        pub size: Cell<i64>,
        /// mtime as unix seconds; 0 = unknown. Set by ensure_stat().
        pub modified: Cell<i64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileObject {
        const NAME: &'static str = "PatinaFileObject";
        type Type = super::FileObject;
        type ParentType = glib::Object;
    }
    impl ObjectImpl for FileObject {}
}

glib::wrapper! {
    pub struct FileObject(ObjectSubclass<file_object::FileObject>);
}

impl FileObject {
    pub fn new(path: &str) -> Self {
        let obj: Self = glib::Object::new();
        let imp = file_object::FileObject::from_obj(&obj);
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        *imp.name.borrow_mut() = name;
        *imp.path.borrow_mut() = path.to_string();
        imp.size.set(-1);
        obj
    }
    pub fn name(&self) -> String {
        file_object::FileObject::from_obj(self).name.borrow().clone()
    }
    pub fn path(&self) -> String {
        file_object::FileObject::from_obj(self).path.borrow().clone()
    }
    /// Stat the file once and cache size/mtime on the object. Cheap to
    /// call repeatedly; the list view calls it when a row is bound, so
    /// only visible rows ever pay for it.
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
    /// True when the file is known to be missing (after ensure_stat).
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
// Shared UI state
// ---------------------------------------------------------------------------

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    sidebar_list: gtk::ListBox,
    /// TagObjects parallel to the sidebar ListBox rows.
    sidebar_rows: RefCell<Vec<TagObject>>,
    /// full_paths of tags whose children are shown in the sidebar.
    expanded_tags: RefCell<HashSet<String>>,
    /// Set while rebuild_sidebar runs, to mute the row-selected handler.
    rebuilding_sidebar: Cell<bool>,
    grid: gtk::GridView,
    column_view: gtk::ColumnView,
    file_store: gio::ListStore,
    /// The four sortable details columns, kept for identity-matching
    /// against the column view sorter's primary sort column.
    name_col: gtk::ColumnViewColumn,
    size_col: gtk::ColumnViewColumn,
    modified_col: gtk::ColumnViewColumn,
    type_col: gtk::ColumnViewColumn,
    /// Current sort column + direction, mirrored from the column
    /// view sorter and persisted in the view-state file.
    sort_key: Cell<sortutil::SortKey>,
    sort_desc: Cell<bool>,
    selection: gtk::SingleSelection,
    list_selection: gtk::SingleSelection,
    /// Active content view (icon grid or details list).
    view: Cell<ViewMode>,
    /// Grid icon size in px (one of ICON_STEPS); shared with the grid
    /// item factory, which is built before Ui exists.
    icon_size: Rc<Cell<u32>>,
    /// Picture previews on/off; shared with the item factories.
    previews: Rc<Cell<bool>>,
    /// Number of files currently in the store (drives the empty page).
    file_count: Cell<usize>,
    content_title: gtk::Label,
    content_stack: gtk::Stack,
    search: gtk::SearchEntry,
    /// None = All Files; Some(tag) = that tag. Meaningless while
    /// `searching` is true.
    current_tag: RefCell<Option<String>>,
    /// Directory being browsed in folder mode, entered when Patina
    /// is handed a folder (e.g. as the default inode/directory
    /// handler). Takes precedence over `current_tag` in refresh_all.
    current_dir: RefCell<Option<String>>,
    searching: Cell<bool>,
    /// Tag the sidebar context menu was opened on.
    context_tag: RefCell<Option<String>>,
}

// ---------------------------------------------------------------------------
// File icons
// ---------------------------------------------------------------------------
//
// The host icon-theme lookup cannot be trusted for mimetype icons: on
// Akinus21's machine (GTK 4.22 + the AKSprayPaint-generated Purple_Haze
// theme) GtkIconTheme resolves only *-symbolic names and returns
// image-missing for every mimetype icon, even though the theme ships
// perfectly good SVGs (x-office-document, image-x-generic, ... all load
// fine via GdkPixbuf). So Patina finds the icon FILES itself: it maps a
// file to a generic icon name, searches the current theme's directories
// on disk (then Adwaita, then hicolor), and renders the file directly.
// If no file turns up it falls back to the normal GIO themed icon.

/// Generic icon names to try for a file, best first, chosen by extension.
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

/// Load `name`'s icon file from the icon themes on disk, as a texture.
/// Searches the active theme, then Adwaita, then hicolor, in the icon
/// theme search path — the directories GtkIconTheme would use if its
/// mimetype lookups worked.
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

thread_local! {
    /// Decoded picture thumbnails, cached per path (None = not
    /// decodable, don't retry). Only files actually bound into a view
    /// are ever loaded.
    static THUMB_CACHE: RefCell<HashMap<String, Option<gtk::gdk::Texture>>> =
        RefCell::new(HashMap::new());
}

fn is_image_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
            | "avif" | "heic"
    )
}

/// Load the picture itself as a texture (at most 256px), cached.
fn thumbnail_texture(path: &Path) -> Option<gtk::gdk::Texture> {
    let key = path.to_string_lossy().to_string();
    if let Some(hit) = THUMB_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let tex = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, 256, 256, true)
        .ok()
        .map(|pb| gtk::gdk::Texture::for_pixbuf(&pb));
    THUMB_CACHE.with(|c| c.borrow_mut().insert(key, tex.clone()));
    tex
}

/// Paint `image` for `path`, using the picture's own thumbnail when
/// previews are on and the file is a picture; the generic icon
/// otherwise (and as fallback for undecodable pictures).
fn paint_file_icon_or_preview(image: &gtk::Image, path: &Path, previews: bool) {
    if previews && is_image_file(path) {
        if let Some(tex) = thumbnail_texture(path) {
            image.set_paintable(Some(&tex));
            return;
        }
    }
    paint_file_icon(image, path);
}

/// Paint `image` with the best icon for the file at `path`: a themed
/// icon file loaded directly when one exists, else the GIO themed icon.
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

// ---------------------------------------------------------------------------
// Views (icon grid / details list) and their persisted state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Grid,
    List,
}

const ICON_STEPS: [u32; 5] = [32, 48, 64, 96, 128];

fn view_state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".local").join("state"))
                .unwrap_or_else(|| PathBuf::from(".local/state"))
        });
    base.join("patina").join("view-state")
}

fn load_view_state() -> (ViewMode, u32, bool, sortutil::SortKey, bool) {
    let mut view = ViewMode::Grid;
    let mut size = 48u32;
    let mut previews = true;
    let mut sort = sortutil::SortKey::Name;
    let mut sort_desc = false;
    if let Ok(text) = std::fs::read_to_string(view_state_path()) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match (k.trim(), v.trim()) {
                    ("view", "list") => view = ViewMode::List,
                    ("view", "grid") => view = ViewMode::Grid,
                    ("previews", "off") => previews = false,
                    ("previews", "on") => previews = true,
                    ("sort_dir", "desc") => sort_desc = true,
                    ("sort_dir", "asc") => sort_desc = false,
                    ("sort", name) => {
                        if let Some(key) = sortutil::SortKey::from_str(name) {
                            sort = key;
                        }
                    }
                    ("icon_size", n) => {
                        if let Ok(n) = n.parse::<u32>() {
                            if ICON_STEPS.contains(&n) {
                                size = n;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (view, size, previews, sort, sort_desc)
}

fn save_view_state(
    view: ViewMode,
    icon_size: u32,
    previews: bool,
    sort: sortutil::SortKey,
    sort_desc: bool,
) {
    let path = view_state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = format!(
        "view={}\nicon_size={}\npreviews={}\nsort={}\nsort_dir={}\n",
        if view == ViewMode::List { "list" } else { "grid" },
        icon_size,
        if previews { "on" } else { "off" },
        sort.as_str(),
        if sort_desc { "desc" } else { "asc" }
    );
    let _ = std::fs::write(path, text);
}

/// Mirror the column view sorter's current primary sort into the
/// Ui cells and the view-state file. Called whenever a header click
/// changes the sort column or direction.
fn persist_sort_from_sorter(ui: &Rc<Ui>, sorter: &gtk::ColumnViewSorter) {
    if let Some(col) = sorter.primary_sort_column() {
        let key = if col == ui.name_col {
            sortutil::SortKey::Name
        } else if col == ui.size_col {
            sortutil::SortKey::Size
        } else if col == ui.modified_col {
            sortutil::SortKey::Modified
        } else if col == ui.type_col {
            sortutil::SortKey::Type
        } else {
            ui.sort_key.get()
        };
        ui.sort_key.set(key);
    }
    ui.sort_desc
        .set(sorter.primary_sort_order() == gtk::SortType::Descending);
    save_view_state(
        ui.view.get(),
        ui.icon_size.get(),
        ui.previews.get(),
        ui.sort_key.get(),
        ui.sort_desc.get(),
    );
}

/// Short human type label for the details view, by extension.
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
        "" => "File",
        _ => "File",
    }
}

/// Build a text column for the details view. `f` formats the cell from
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

fn timing_on() -> bool {
    std::env::var_os("PATINA_TIMING").is_some()
}

fn toast(ui: &Rc<Ui>, msg: &str) {
    ui.toasts.add_toast(adw::Toast::new(msg));
}

fn main() {
    let app = adw::Application::builder()
        .application_id("com.akinus21.patina")
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    // The UI is built once. Later invocations — including the
    // command line a launcher forwards when Patina is already
    // running (e.g. `gio open <folder>` with Patina as the default
    // folder handler) — reuse it and just navigate.
    let ui_slot: Rc<RefCell<Option<Rc<Ui>>>> = Rc::new(RefCell::new(None));
    {
        let ui_slot = ui_slot.clone();
        app.connect_activate(move |app| {
            let ui = ensure_ui(&ui_slot, app);
            ui.window.present();
        });
    }
    {
        let ui_slot = ui_slot.clone();
        app.connect_command_line(move |app, cmdline| {
            let ui = ensure_ui(&ui_slot, app);
            // First positional argument that resolves to an existing
            // path wins; a file means "show the folder it lives in".
            // for_commandline_arg accepts plain paths and file://
            // URIs alike (desktop launchers pass URIs via %U).
            let target = cmdline.arguments().into_iter().skip(1).find_map(|a| {
                let p = gio::File::for_commandline_arg(&a).path()?;
                if p.is_dir() {
                    Some(p)
                } else if p.is_file() {
                    p.parent().map(|d| d.to_path_buf())
                } else {
                    None
                }
            });
            if let Some(dir) = target {
                // The DB stores canonical paths (/var/home/... on
                // Fedora atomic), so canonicalize before querying.
                if let Ok(canon) = dir.canonicalize() {
                    if let Some(dir) = canon.to_str() {
                        show_dir(&ui, dir.to_string());
                    }
                }
            }
            ui.window.present();
            glib::ExitCode::SUCCESS
        });
    }
    app.run();
}

fn ensure_ui(slot: &Rc<RefCell<Option<Rc<Ui>>>>, app: &adw::Application) -> Rc<Ui> {
    if let Some(ui) = slot.borrow().as_ref() {
        return ui.clone();
    }
    let ui = build_ui(app);
    *slot.borrow_mut() = Some(ui.clone());
    ui
}

// ---------------------------------------------------------------------------
// Data loading
// ---------------------------------------------------------------------------

fn tag_object_from_node(node: &db::TagNode, depth: u32) -> TagObject {
    let children = node
        .children
        .iter()
        .map(|child| tag_object_from_node(child, depth + 1))
        .collect();
    TagObject::new(&node.label, &node.full_path, false, depth, children)
}

/// The sidebar is a flat gtk::ListBox, not a ListView/TreeListModel: on
/// GTK 4.22 the virtualized list stack collapsed every row after the
/// first to a few pixels. Flatten the tag tree into visible rows —
/// children appear only under expanded parents.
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
    if let Ok(conn) = db::open_ro() {
        if let Ok(tags) = db::all_tags(&conn) {
            let names: Vec<String> = tags.into_iter().map(|(_, n, _)| n).collect();
            for node in db::build_tree(&names) {
                let tag = tag_object_from_node(&node, 0);
                walk(&tag, expanded, &mut rows);
            }
        }
    }
    rows
}

/// Rebuild the sidebar ListBox from the DB, preserving the selection.
fn rebuild_sidebar(ui: &Rc<Ui>) {
    ui.rebuilding_sidebar.set(true);
    while let Some(child) = ui.sidebar_list.first_child() {
        ui.sidebar_list.remove(&child);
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
                rebuild_sidebar(&ui2);
            });
            hbox.append(&toggle);
        }
        let image = gtk::Image::from_icon_name(if tag.is_all() {
            "folder-symbolic"
        } else {
            "folder-symbolic"
        });
        image.set_valign(gtk::Align::Center);
        let label = gtk::Label::new(Some(&tag.label()));
        label.set_halign(gtk::Align::Start);
        label.set_valign(gtk::Align::Center);
        hbox.append(&image);
        hbox.append(&label);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&hbox));
        ui.sidebar_list.append(&row);
    }
    // Restore the selection to the tag being browsed.
    let current = ui.current_tag.borrow().clone();
    let select_idx = match &current {
        None => Some(0),
        Some(path) => rows.iter().position(|t| &t.full_path() == path).map(|i| i as i32),
    };
    if let Some(idx) = select_idx {
        if let Some(row) = ui.sidebar_list.row_at_index(idx) {
            ui.sidebar_list.select_row(Some(&row));
        }
    }
    *ui.sidebar_rows.borrow_mut() = rows;
    ui.rebuilding_sidebar.set(false);
}

fn fill_files(ui: &Rc<Ui>, paths: &[String]) {
    // Replace the store's contents with ONE splice. Appending 15k items
    // one by one made the bound views process 15k items-changed signals
    // and cost ~11s of CPU before the window could appear; a single
    // splice is one signal for the whole batch.
    let t = std::time::Instant::now();
    let objects: Vec<FileObject> = paths.iter().map(|p| FileObject::new(p)).collect();
    let old = ui.file_store.n_items();
    ui.file_store.splice(0, old, &objects);
    ui.file_count.set(paths.len());
    update_content_page(ui);
    if timing_on() {
        eprintln!("[patina-timing] fill {} files: {:?}", paths.len(), t.elapsed());
    }
}

/// Show the stack page matching the current state: the empty page when
/// there are no files, else the active view's page.
fn update_content_page(ui: &Rc<Ui>) {
    let name = if ui.file_count.get() == 0 {
        "empty"
    } else {
        match ui.view.get() {
            ViewMode::Grid => "grid",
            ViewMode::List => "list",
        }
    };
    ui.content_stack.set_visible_child_name(name);
}

/// Paths of the files currently in the store, in display order.
fn store_paths(ui: &Rc<Ui>) -> Vec<String> {
    (0..ui.file_store.n_items())
        .filter_map(|i| ui.file_store.item(i))
        .filter_map(|o| o.downcast::<FileObject>().ok())
        .map(|f| f.path())
        .collect()
}

/// Folder mode: show every tagged file located under `dir`,
/// recursively. Entered when Patina is handed a directory, e.g. as
/// the default handler for inode/directory.
fn show_dir(ui: &Rc<Ui>, dir: String) {
    ui.searching.set(false);
    *ui.current_tag.borrow_mut() = None;
    let t = std::time::Instant::now();
    let result = db::open_ro().and_then(|conn| db::files_under_dir(&conn, &dir));
    if timing_on() {
        eprintln!("[patina-timing] query dir {:?}: {:?}", dir, t.elapsed());
    }
    match result {
        Ok(paths) => {
            ui.content_title.set_text(&format!(
                "{} — {} file{}",
                dir,
                paths.len(),
                if paths.len() == 1 { "" } else { "s" }
            ));
            fill_files(ui, &paths);
        }
        Err(e) => {
            ui.content_title.set_text(&dir);
            toast(ui, &e);
            fill_files(ui, &[]);
        }
    }
    *ui.current_dir.borrow_mut() = Some(dir);
}

fn show_tag(ui: &Rc<Ui>, tag: Option<String>) {
    ui.searching.set(false);
    *ui.current_dir.borrow_mut() = None;
    let label = tag.clone().unwrap_or_else(|| "All Files".to_string());
    let t = std::time::Instant::now();
    let result = db::open_ro().and_then(|conn| db::files_for_tag(&conn, tag.as_deref()));
    if timing_on() {
        eprintln!(
            "[patina-timing] query {:?}: {:?}",
            label,
            t.elapsed()
        );
    }
    match result {
        Ok(paths) => {
            ui.content_title.set_text(&format!(
                "{} — {} file{}",
                label,
                paths.len(),
                if paths.len() == 1 { "" } else { "s" }
            ));
            fill_files(ui, &paths);
        }
        Err(e) => {
            ui.content_title.set_text(&label);
            toast(ui, &e);
            fill_files(ui, &[]);
        }
    }
    *ui.current_tag.borrow_mut() = tag;
}

fn refresh_all(ui: &Rc<Ui>) {
    rebuild_sidebar(ui);
    if ui.searching.get() {
        return;
    }
    // Folder mode wins over the tag being browsed. (Clone into a
    // local first: a borrow in an if-let scrutinee would live for
    // the whole block and show_dir borrows current_dir mutably.)
    let dir = ui.current_dir.borrow().clone();
    if let Some(dir) = dir {
        show_dir(ui, dir);
    } else {
        let current = ui.current_tag.borrow().clone();
        show_tag(ui, current);
    }
}

fn selected_file(ui: &Rc<Ui>) -> Option<FileObject> {
    ui.selection
        .selected_item()
        .and_then(|o| o.downcast::<FileObject>().ok())
}

fn open_file(ui: &Rc<Ui>, file: &FileObject) {
    let path = file.path();
    let uri = gio::File::for_path(&path).uri();
    if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
        toast(ui, &format!("Could not open {}: {}", file.name(), e));
    }
}

fn current_real_tag(ui: &Rc<Ui>) -> Option<String> {
    if ui.searching.get() {
        None
    } else {
        ui.current_tag.borrow().clone()
    }
}

fn tag_paths_into(ui: &Rc<Ui>, tag: &str, paths: &[String]) {
    let mut errors = Vec::new();
    for p in paths {
        if let Err(e) = backend::tag_file(p, tag) {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        toast(
            ui,
            &format!("Tagged {} file{} into {}", paths.len(), if paths.len() == 1 { "" } else { "s" }, tag),
        );
    } else {
        toast(ui, &errors.join("; "));
    }
    refresh_all(ui);
}

// ---------------------------------------------------------------------------
// Small modal prompt (name / optional second field), no API roulette
// ---------------------------------------------------------------------------

fn prompt_dialog(
    ui: &Rc<Ui>,
    title: &str,
    field_labels: &[&str],
    ok_label: &str,
    on_ok: impl Fn(Vec<String>) + 'static,
) {
    let dialog = gtk::Window::builder()
        .transient_for(&ui.window)
        .modal(true)
        .title(title)
        .default_width(360)
        .build();
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(18);
    vbox.set_margin_bottom(18);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);
    let mut entries = Vec::new();
    for label in field_labels {
        let entry = gtk::Entry::builder()
            .placeholder_text(*label)
            .activates_default(true)
            .build();
        vbox.append(&entry);
        entries.push(entry);
    }
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label(ok_label);
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    vbox.append(&buttons);
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
    layout.append(&header);
    layout.append(&vbox);
    dialog.set_child(Some(&layout));
    dialog.set_default_widget(Some(&ok));

    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    if let Some(first) = entries.first() {
        first.grab_focus();
    }
    let d2 = dialog.clone();
    ok.connect_clicked(move |_| {
        let values: Vec<String> = entries.iter().map(|e| e.text().to_string()).collect();
        d2.close();
        on_ok(values);
    });
    dialog.present();
}

// ---------------------------------------------------------------------------
// Context-menu helpers
// ---------------------------------------------------------------------------

/// Position (model index) of the direct child of `container` under
/// the pointer, recorded on each cell at bind time.
fn child_position_at(container: &gtk::Widget, x: f64, y: f64) -> Option<u32> {
    // Walk up from the picked widget: the first ancestor carrying a
    // recorded position is the cell (list-internal wrapper widgets sit
    // between the cell and the view, so don't assume a fixed depth).
    let mut target = container.pick(x, y, gtk::PickFlags::DEFAULT)?;
    loop {
        if let Some(pos) = unsafe { target.data::<u32>("patina-position") } {
            return Some(unsafe { *pos.as_ptr() });
        }
        if target == *container {
            return None;
        }
        target = target.parent()?;
    }
}

fn popup_menu(parent: &gtk::Widget, menu: &gio::Menu, x: f64, y: f64) {
    let popover = gtk::PopoverMenu::from_model(Some(menu));
    popover.set_parent(parent);
    popover.set_has_arrow(false);
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    popover.popup();
    // Unparent after it closes so the next right-click can build a
    // fresh one without GTK warnings about reparenting.
    popover.connect_closed(|p| p.unparent());
}

// ---------------------------------------------------------------------------
// UI construction
// ---------------------------------------------------------------------------

fn build_ui(app: &adw::Application) -> Rc<Ui> {
    let (init_view, init_size, init_previews, init_sort, init_sort_desc) = load_view_state();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Patina")
        .default_width(1100)
        .default_height(700)
        .build();

    // --- header bar -------------------------------------------------
    let header = adw::HeaderBar::new();
    let new_tag_btn = gtk::Button::from_icon_name("list-add-symbolic");
    new_tag_btn.set_tooltip_text(Some("New Tag"));
    let add_files_btn = gtk::Button::from_icon_name("document-open-symbolic");
    add_files_btn.set_tooltip_text(Some("Add Files to Tag"));
    let new_file_btn = gtk::Button::from_icon_name("document-new-symbolic");
    new_file_btn.set_tooltip_text(Some("New File in Tag"));
    let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Refresh"));
    header.pack_start(&new_tag_btn);
    header.pack_start(&add_files_btn);
    header.pack_start(&new_file_btn);
    header.pack_end(&refresh_btn);
    // View switcher (icon grid / details list) and grid icon zoom.
    let view_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    view_box.add_css_class("linked");
    let grid_btn = gtk::ToggleButton::new();
    grid_btn.set_child(Some(&gtk::Image::from_icon_name("view-grid-symbolic")));
    grid_btn.set_tooltip_text(Some("Icons View"));
    let list_btn = gtk::ToggleButton::new();
    list_btn.set_child(Some(&gtk::Image::from_icon_name("view-list-symbolic")));
    list_btn.set_tooltip_text(Some("Details View"));
    list_btn.set_group(Some(&grid_btn));
    grid_btn.set_active(init_view == ViewMode::Grid);
    list_btn.set_active(init_view == ViewMode::List);
    view_box.append(&grid_btn);
    view_box.append(&list_btn);
    let zoom_out_btn = gtk::Button::from_icon_name("zoom-out-symbolic");
    zoom_out_btn.set_tooltip_text(Some("Smaller Icons"));
    let zoom_in_btn = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_in_btn.set_tooltip_text(Some("Larger Icons"));
    zoom_out_btn.set_sensitive(init_view == ViewMode::Grid);
    zoom_in_btn.set_sensitive(init_view == ViewMode::Grid);
    header.pack_end(&view_box);
    header.pack_end(&zoom_in_btn);
    header.pack_end(&zoom_out_btn);
    let preview_btn = gtk::ToggleButton::new();
    preview_btn.set_child(Some(&gtk::Image::from_icon_name("image-x-generic-symbolic")));
    preview_btn.set_tooltip_text(Some("Picture Previews"));
    preview_btn.set_active(init_previews);
    header.pack_end(&preview_btn);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search files and tags — fuzzy, or a regex"));
    search.set_width_chars(36);
    header.set_title_widget(Some(&search));

    // --- sidebar ----------------------------------------------------
    let sidebar_list = gtk::ListBox::new();
    sidebar_list.set_selection_mode(gtk::SelectionMode::Single);
    sidebar_list.add_css_class("navigation-sidebar");
    let sidebar_scroll = gtk::ScrolledWindow::builder()
        .child(&sidebar_list)
        .width_request(250)
        // Expand to fill the sidebar. Without this the scroller keeps its
        // ~58px natural height inside the full-height box and clips every
        // tag row below the first — the "cut off tag names" bug (measured
        // on-device: viewport 58px vs the list's 124px).
        .vexpand(true)
        .build();
    let sidebar_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let sidebar_heading = gtk::Label::new(Some("Tags"));
    sidebar_heading.add_css_class("title-4");
    sidebar_heading.set_halign(gtk::Align::Start);
    sidebar_heading.set_margin_top(12);
    sidebar_heading.set_margin_bottom(12);
    sidebar_heading.set_margin_start(12);
    sidebar_heading.set_margin_end(12);
    sidebar_box.append(&sidebar_heading);
    sidebar_box.append(&sidebar_scroll);

    // --- content ----------------------------------------------------
    let file_store = gio::ListStore::new::<FileObject>();
    let selection = gtk::SingleSelection::new(Some(file_store.clone()));
    let icon_size: Rc<Cell<u32>> = Rc::new(Cell::new(init_size));
    let previews: Rc<Cell<bool>> = Rc::new(Cell::new(init_previews));
    let grid_factory = gtk::SignalListItemFactory::new();
    grid_factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 4);
        vbox.set_margin_top(6);
        vbox.set_margin_bottom(6);
        vbox.set_margin_start(6);
        vbox.set_margin_end(6);
        vbox.set_size_request(112, -1);
        let image = gtk::Image::new();
        image.set_pixel_size(48);
        let label = gtk::Label::new(None);
        label.set_wrap(true);
        label.set_justify(gtk::Justification::Center);
        label.set_lines(2);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_max_width_chars(14);
        vbox.append(&image);
        vbox.append(&label);
        item.set_child(Some(&vbox));
    });
    let icon_size_bind = icon_size.clone();
    let previews_bind = previews.clone();
    grid_factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let file = item.item().and_then(|o| o.downcast::<FileObject>().ok()).unwrap();
        let vbox = item.child().unwrap();
        let image = vbox.first_child().and_then(|c| c.downcast::<gtk::Image>().ok()).unwrap();
        let label = vbox.last_child().and_then(|c| c.downcast::<gtk::Label>().ok()).unwrap();
        label.set_text(&file.name());
        let size = icon_size_bind.get();
        image.set_pixel_size(size as i32);
        vbox.set_size_request(size as i32 + 64, -1);
        let gfile = gio::File::for_path(file.path());
        let exists = gfile.query_exists(gio::Cancellable::NONE);
        paint_file_icon_or_preview(&image, Path::new(&file.path()), previews_bind.get());
        image.set_opacity(if exists { 1.0 } else { 0.45 });
        if exists {
            label.remove_css_class("dim-label");
        } else {
            label.add_css_class("dim-label");
        }
        unsafe { vbox.set_data::<u32>("patina-position", item.position()) };
    });
    let grid = gtk::GridView::new(Some(selection.clone()), Some(grid_factory));
    grid.set_max_columns(12);
    let grid_scroll = gtk::ScrolledWindow::builder().child(&grid).hexpand(true).vexpand(true).build();

    // --- details list view (same store, own selection) ---------------
    let list_selection = gtk::SingleSelection::new(Some(file_store.clone()));
    let column_view = gtk::ColumnView::new(Some(list_selection.clone()));
    column_view.set_show_row_separators(true);
    column_view.set_show_column_separators(true);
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
    let previews_name = previews.clone();
    name_factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let file = item.item().and_then(|o| o.downcast::<FileObject>().ok()).unwrap();
        let hbox = item.child().unwrap();
        let image = hbox.first_child().and_then(|c| c.downcast::<gtk::Image>().ok()).unwrap();
        let label = hbox.last_child().and_then(|c| c.downcast::<gtk::Label>().ok()).unwrap();
        file.ensure_stat();
        paint_file_icon_or_preview(&image, Path::new(&file.path()), previews_name.get());
        label.set_text(&file.name());
        if file.is_missing() {
            label.add_css_class("dim-label");
            image.set_opacity(0.45);
        } else {
            label.remove_css_class("dim-label");
            image.set_opacity(1.0);
        }
    });
    // Column sorters: ascending comparators only — the column view
    // sorter applies the direction (a header click toggles it and
    // shows the arrow). Name sorts naturally (file2 before file10,
    // case-insensitive); Size and Modified compare the stat'ed
    // values numerically/chronologically, never lexically.
    let name_sorter = gtk::CustomSorter::new(|a, b| {
        let (Some(fa), Some(fb)) = (a.downcast_ref::<FileObject>(), b.downcast_ref::<FileObject>())
        else {
            return gtk::Ordering::Equal;
        };
        sortutil::natural_cmp(&fa.name(), &fb.name())
            .then_with(|| sortutil::natural_cmp(&fa.path(), &fb.path()))
            .into()
    });
    let size_sorter = gtk::CustomSorter::new(|a, b| {
        let (Some(fa), Some(fb)) = (a.downcast_ref::<FileObject>(), b.downcast_ref::<FileObject>())
        else {
            return gtk::Ordering::Equal;
        };
        fa.ensure_stat();
        fb.ensure_stat();
        fa.size().cmp(&fb.size()).into()
    });
    let modified_sorter = gtk::CustomSorter::new(|a, b| {
        let (Some(fa), Some(fb)) = (a.downcast_ref::<FileObject>(), b.downcast_ref::<FileObject>())
        else {
            return gtk::Ordering::Equal;
        };
        fa.ensure_stat();
        fb.ensure_stat();
        fa.modified().cmp(&fb.modified()).into()
    });
    let type_sorter = gtk::CustomSorter::new(|a, b| {
        let (Some(fa), Some(fb)) = (a.downcast_ref::<FileObject>(), b.downcast_ref::<FileObject>())
        else {
            return gtk::Ordering::Equal;
        };
        sortutil::natural_cmp(
            type_label(Path::new(&fa.path())),
            type_label(Path::new(&fb.path())),
        )
        .then_with(|| sortutil::natural_cmp(&fa.name(), &fb.name()))
        .into()
    });
    let name_col = gtk::ColumnViewColumn::new(Some("Name"), Some(name_factory));
    name_col.set_expand(true);
    name_col.set_resizable(true);
    name_col.set_sorter(Some(&name_sorter));
    column_view.append_column(&name_col);
    let size_col = text_column("Size", true, 90, |f| {
        if f.size() < 0 {
            "—".to_string()
        } else {
            glib::format_size(f.size() as u64).to_string()
        }
    });
    size_col.set_sorter(Some(&size_sorter));
    column_view.append_column(&size_col);
    let modified_col = text_column("Modified", false, 160, |f| {
        if f.modified() <= 0 {
            "—".to_string()
        } else {
            glib::DateTime::from_unix_local(f.modified())
                .and_then(|dt| dt.format("%Y-%m-%d %H:%M"))
                .map(|s| s.to_string())
                .unwrap_or_else(|_| "—".to_string())
        }
    });
    modified_col.set_sorter(Some(&modified_sorter));
    column_view.append_column(&modified_col);
    let type_col = text_column("Type", false, 150, |f| {
        type_label(Path::new(&f.path())).to_string()
    });
    type_col.set_sorter(Some(&type_sorter));
    column_view.append_column(&type_col);
    // Route both views' models through the column view's sorter:
    // header clicks in the details view then sort the shared model
    // (so the grid follows the same order), with the direction
    // indicator in the header.
    let sort_model = gtk::SortListModel::new(Some(file_store.clone()), column_view.sorter());
    selection.set_model(Some(&sort_model));
    list_selection.set_model(Some(&sort_model));
    let list_scroll = gtk::ScrolledWindow::builder().child(&column_view).hexpand(true).vexpand(true).build();

    let empty_page = adw::StatusPage::builder()
        .icon_name("folder-symbolic")
        .title("No Files")
        .description("Drop files here, or use Add Files, to tag them into this tag.")
        .build();
    let content_stack = gtk::Stack::new();
    content_stack.add_named(&grid_scroll, Some("grid"));
    content_stack.add_named(&list_scroll, Some("list"));
    content_stack.add_named(&empty_page, Some("empty"));

    let content_title = gtk::Label::new(Some("All Files"));
    content_title.add_css_class("title-4");
    content_title.set_halign(gtk::Align::Start);
    content_title.set_margin_top(12);
    content_title.set_margin_bottom(12);
    content_title.set_margin_start(12);
    content_title.set_margin_end(12);
    let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content_box.append(&content_title);
    content_box.append(&content_stack);

    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(&sidebar_box));
    paned.set_end_child(Some(&content_box));
    paned.set_position(250);
    paned.set_resize_start_child(false);
    paned.set_shrink_start_child(false);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&paned));

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&toolbar));
    window.set_content(Some(&toasts));

    let ui = Rc::new(Ui {
        window: window.clone(),
        toasts,
        sidebar_list: sidebar_list.clone(),
        sidebar_rows: RefCell::new(Vec::new()),
        expanded_tags: RefCell::new(HashSet::new()),
        rebuilding_sidebar: Cell::new(false),
        grid: grid.clone(),
        column_view: column_view.clone(),
        file_store,
        name_col: name_col.clone(),
        size_col: size_col.clone(),
        modified_col: modified_col.clone(),
        type_col: type_col.clone(),
        sort_key: Cell::new(init_sort),
        sort_desc: Cell::new(init_sort_desc),
        selection: selection.clone(),
        list_selection: list_selection.clone(),
        view: Cell::new(init_view),
        icon_size: icon_size.clone(),
        previews: previews.clone(),
        file_count: Cell::new(0),
        content_title,
        content_stack,
        search: search.clone(),
        current_tag: RefCell::new(None),
        current_dir: RefCell::new(None),
        searching: Cell::new(false),
        context_tag: RefCell::new(None),
    });

    // Column sorting: persist every header-click change, then
    // restore the persisted sort (default: Name ascending).
    if let Some(sorter) = column_view
        .sorter()
        .and_then(|s| s.downcast::<gtk::ColumnViewSorter>().ok())
    {
        let ui2 = ui.clone();
        sorter.connect_primary_sort_column_notify(move |s| {
            persist_sort_from_sorter(&ui2, s);
        });
        let ui2 = ui.clone();
        sorter.connect_primary_sort_order_notify(move |s| {
            persist_sort_from_sorter(&ui2, s);
        });
    }
    {
        let sort_col = match init_sort {
            sortutil::SortKey::Name => &name_col,
            sortutil::SortKey::Size => &size_col,
            sortutil::SortKey::Modified => &modified_col,
            sortutil::SortKey::Type => &type_col,
        };
        column_view.sort_by_column(
            Some(sort_col),
            if init_sort_desc {
                gtk::SortType::Descending
            } else {
                gtk::SortType::Ascending
            },
        );
    }

    // View switcher + icon zoom wiring.
    {
        let ui2 = ui.clone();
        let zo = zoom_out_btn.clone();
        let zi = zoom_in_btn.clone();
        grid_btn.connect_toggled(move |btn| {
            if btn.is_active() {
                ui2.view.set(ViewMode::Grid);
                zo.set_sensitive(true);
                zi.set_sensitive(true);
                update_content_page(&ui2);
                save_view_state(ui2.view.get(), ui2.icon_size.get(), ui2.previews.get(), ui2.sort_key.get(), ui2.sort_desc.get());
            }
        });
    }
    {
        let ui2 = ui.clone();
        let zo = zoom_out_btn.clone();
        let zi = zoom_in_btn.clone();
        list_btn.connect_toggled(move |btn| {
            if btn.is_active() {
                ui2.view.set(ViewMode::List);
                zo.set_sensitive(false);
                zi.set_sensitive(false);
                update_content_page(&ui2);
                save_view_state(ui2.view.get(), ui2.icon_size.get(), ui2.previews.get(), ui2.sort_key.get(), ui2.sort_desc.get());
            }
        });
    }
    {
        let ui2 = ui.clone();
        zoom_in_btn.connect_clicked(move |_| {
            let cur = ui2.icon_size.get();
            if let Some(next) = ICON_STEPS.iter().copied().filter(|s| *s > cur).min() {
                ui2.icon_size.set(next);
                save_view_state(ui2.view.get(), next, ui2.previews.get(), ui2.sort_key.get(), ui2.sort_desc.get());
                let paths = store_paths(&ui2);
                fill_files(&ui2, &paths);
            }
        });
    }
    {
        let ui2 = ui.clone();
        zoom_out_btn.connect_clicked(move |_| {
            let cur = ui2.icon_size.get();
            if let Some(prev) = ICON_STEPS.iter().copied().filter(|s| *s < cur).max() {
                ui2.icon_size.set(prev);
                save_view_state(ui2.view.get(), prev, ui2.previews.get(), ui2.sort_key.get(), ui2.sort_desc.get());
                let paths = store_paths(&ui2);
                fill_files(&ui2, &paths);
            }
        });
    }

    // Picture preview toggle: flip the flag and rebind so visible
    // pictures swap between thumbnails and generic icons.
    {
        let ui2 = ui.clone();
        preview_btn.connect_toggled(move |btn| {
            let on = btn.is_active();
            ui2.previews.set(on);
            save_view_state(ui2.view.get(), ui2.icon_size.get(), on, ui2.sort_key.get(), ui2.sort_desc.get());
            let paths = store_paths(&ui2);
            fill_files(&ui2, &paths);
        });
    }

    wire_events(&ui, new_tag_btn, add_files_btn, new_file_btn, refresh_btn);
    window.present();
    // Load the files AFTER the window is on screen: filling the model
    // is the expensive part of startup, so run it from an idle callback
    // and let the window appear immediately, populated a beat later.
    let ui_idle = ui.clone();
    glib::idle_add_local_once(move || refresh_all(&ui_idle));
    ui
}

// ---------------------------------------------------------------------------
// Event wiring
// ---------------------------------------------------------------------------

/// Remove `file` from the tag being browsed: untag the current tag
/// and every descendant tag the file carries (a file shown under
/// `school` may only be tagged `school/art` — removing it from the
/// folder means removing what put it there).
fn untag_selected(ui: &Rc<Ui>) {
    let Some(file) = selected_file(ui) else { return };
    untag_file_object(ui, &file);
}

fn untag_file_object(ui: &Rc<Ui>, file: &FileObject) {
    let Some(tag) = current_real_tag(ui) else {
        toast(ui, "Select a tag first — in All Files or search results there is no folder to remove from.");
        return;
    };
    let path = file.path();
    let tags = db::open_ro()
        .and_then(|conn| db::tags_for_file(&conn, &path))
        .unwrap_or_default();
    let mut removed = 0;
    for t in &tags {
        if t == &tag || t.starts_with(&format!("{}/", tag)) {
            if backend::untag_file(&path, t).is_ok() {
                removed += 1;
            }
        }
    }
    if removed == 0 {
        // Fall back to the plain untag of the browsed tag itself.
        let _ = backend::untag_file(&path, &tag);
    }
    toast(ui, &format!("Removed {} from {}", file.name(), tag));
    refresh_all(ui);
}

fn wire_events(
    ui: &Rc<Ui>,
    new_tag_btn: gtk::Button,
    add_files_btn: gtk::Button,
    new_file_btn: gtk::Button,
    refresh_btn: gtk::Button,
) {
    // Sidebar selection → show that tag's files.
    {
        let ui = ui.clone();
        let list = ui.sidebar_list.clone();
        list.connect_row_selected(move |_, row| {
            if ui.rebuilding_sidebar.get() {
                return;
            }
            let Some(row) = row else { return };
            let idx = row.index();
            let tag = ui.sidebar_rows.borrow().get(idx as usize).cloned();
            if let Some(tag) = tag {
                if tag.is_all() {
                    show_tag(&ui, None);
                } else {
                    show_tag(&ui, Some(tag.full_path()));
                }
            }
        });
    }

    // Double-click a file → open it.
    {
        let ui2 = ui.clone();
        ui.grid.connect_activate(move |_, position| {
            if let Some(obj) = ui2.file_store.item(position) {
                if let Ok(file) = obj.downcast::<FileObject>() {
                    open_file(&ui2, &file);
                }
            }
        });
    }

    // Context-menu actions.
    let actions = gio::SimpleActionGroup::new();
    {
        let ui = ui.clone();
        let a = gio::SimpleAction::new("open", None);
        a.connect_activate(move |_, _| {
            if let Some(f) = selected_file(&ui) {
                open_file(&ui, &f);
            }
        });
        actions.add_action(&a);
    }
    {
        let ui = ui.clone();
        let a = gio::SimpleAction::new("reveal", None);
        a.connect_activate(move |_, _| {
            if let Some(f) = selected_file(&ui) {
                if let Some(parent) = std::path::Path::new(&f.path()).parent() {
                    let uri = gio::File::for_path(parent).uri();
                    let _ = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>);
                }
            }
        });
        actions.add_action(&a);
    }
    {
        let ui = ui.clone();
        let a = gio::SimpleAction::new("untag", None);
        a.connect_activate(move |_, _| untag_selected(&ui));
        actions.add_action(&a);
    }
    {
        let ui = ui.clone();
        let a = gio::SimpleAction::new("delete-tag", None);
        a.connect_activate(move |_, _| {
            let Some(tag) = ui.context_tag.borrow().clone() else { return };
            let ui2 = ui.clone();
            prompt_confirm(
                &ui,
                &format!("Delete tag '{}'?", tag),
                "Files are never deleted — they only lose this tag (and its subtree).",
                "Delete Tag",
                move || match backend::delete_tag(&tag) {
                    Ok(_) => {
                        toast(&ui2, &format!("Deleted tag {}", tag));
                        *ui2.current_tag.borrow_mut() = None;
                        refresh_all(&ui2);
                    }
                    Err(e) => toast(&ui2, &e),
                },
            );
        });
        actions.add_action(&a);
    }
    ui.window.insert_action_group("win", Some(&actions));

    // Right-click on the file grid.
    {
        let ui = ui.clone();
        let grid = ui.grid.clone();
        let gesture = gtk::GestureClick::new();
        gesture.set_button(3);
        gesture.connect_pressed(move |_, _, x, y| {
            if let Some(pos) = child_position_at(ui.grid.upcast_ref(), x, y) {
                ui.selection.set_selected(pos);
                let menu = gio::Menu::new();
                menu.append(Some("Open"), Some("win.open"));
                menu.append(Some("Show in Folder"), Some("win.reveal"));
                menu.append(Some("Remove from Tag"), Some("win.untag"));
                popup_menu(ui.grid.upcast_ref(), &menu, x, y);
            }
        });
        grid.add_controller(gesture);
    }

    // Right-click on the tag list.
    {
        let ui = ui.clone();
        let gesture = gtk::GestureClick::new();
        gesture.set_button(3);
        let list = ui.sidebar_list.clone();
        let list_in = list.clone();
        gesture.connect_pressed(move |_, _, x, y| {
            if let Some(row) = list_in.row_at_y(y as i32) {
                let idx = row.index();
                let tag = ui.sidebar_rows.borrow().get(idx as usize).cloned();
                if let Some(tag) = tag {
                    if !tag.is_all() {
                        *ui.context_tag.borrow_mut() = Some(tag.full_path());
                        let menu = gio::Menu::new();
                        menu.append(Some("Delete Tag"), Some("win.delete-tag"));
                        popup_menu(list_in.upcast_ref(), &menu, x, y);
                    }
                }
            }
        });
        list.add_controller(gesture);
    }

    // Delete key removes the selected file from the tag.
    {
        let ui = ui.clone();
        let grid = ui.grid.clone();
        let key = gtk::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Delete {
                untag_selected(&ui);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        grid.add_controller(key);
    }

    // Details list: double-click opens the file; Delete untags the
    // list's selection.
    {
        let ui = ui.clone();
        let cv = ui.column_view.clone();
        cv.connect_activate(move |_, position| {
            if let Some(obj) = ui.list_selection.item(position) {
                if let Ok(file) = obj.downcast::<FileObject>() {
                    open_file(&ui, &file);
                }
            }
        });
    }
    {
        let ui = ui.clone();
        let list = ui.column_view.clone();
        let key = gtk::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Delete {
                if let Some(obj) = ui.list_selection.selected_item() {
                    if let Ok(file) = obj.downcast::<FileObject>() {
                        untag_file_object(&ui, &file);
                    }
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        list.add_controller(key);
    }

    // Drag & drop files in → tag them.
    for target_widget in [ui.grid.upcast_ref::<gtk::Widget>().clone(), ui.content_stack.upcast_ref::<gtk::Widget>().clone()] {
        let ui = ui.clone();
        let drop = gtk::DropTarget::new(gtk::gdk::FileList::static_type(), gtk::gdk::DragAction::COPY);
        drop.connect_drop(move |_, value, _, _| {
            let Ok(file_list) = value.get::<gtk::gdk::FileList>() else { return false };
            let Some(tag) = current_real_tag(&ui) else {
                toast(&ui, "Select a tag first, then drop files into it.");
                return false;
            };
            let paths: Vec<String> = file_list
                .files()
                .iter()
                .filter_map(|f| f.path().map(|p| p.to_string_lossy().to_string()))
                .collect();
            if paths.is_empty() {
                return false;
            }
            tag_paths_into(&ui, &tag, &paths);
            true
        });
        target_widget.add_controller(drop);
    }

    // Header buttons.
    {
        let ui = ui.clone();
        new_tag_btn.connect_clicked(move |_| {
            let ui2 = ui.clone();
            prompt_dialog(
                &ui,
                "New Tag",
                &["Tag name (use / for hierarchy, e.g. school/art)", "Description"],
                "Create",
                move |values| {
                    let name = values.first().map(|s| s.trim().to_string()).unwrap_or_default();
                    if name.is_empty() {
                        return;
                    }
                    let desc = values.get(1).map(|s| s.trim().to_string()).unwrap_or_default();
                    match backend::new_tag(&name, &desc) {
                        Ok(_) => {
                            toast(&ui2, &format!("Created tag {}", name));
                            refresh_all(&ui2);
                        }
                        Err(e) => toast(&ui2, &e),
                    }
                },
            );
        });
    }
    {
        let ui = ui.clone();
        add_files_btn.connect_clicked(move |_| {
            let Some(tag) = current_real_tag(&ui) else {
                toast(&ui, "Select a tag first, then add files to it.");
                return;
            };
            let dialog = gtk::FileDialog::builder()
                .title(format!("Add Files to {}", tag))
                .modal(true)
                .build();
            let ui2 = ui.clone();
            dialog.open_multiple(
                Some(&ui.window),
                gio::Cancellable::NONE,
                move |result| {
                    if let Ok(files) = result {
                        let mut paths = Vec::new();
                        for i in 0..files.n_items() {
                            if let Some(obj) = files.item(i) {
                                if let Ok(f) = obj.downcast::<gio::File>() {
                                    if let Some(p) = f.path() {
                                        paths.push(p.to_string_lossy().to_string());
                                    }
                                }
                            }
                        }
                        if !paths.is_empty() {
                            tag_paths_into(&ui2, &tag, &paths);
                        }
                    }
                },
            );
        });
    }
    {
        let ui = ui.clone();
        new_file_btn.connect_clicked(move |_| {
            let Some(tag) = current_real_tag(&ui) else {
                toast(&ui, "Select a tag first, then save the file into it.");
                return;
            };
            // A real save dialog: pick the folder and file name with
            // the standard GTK file chooser (it handles overwrite
            // confirmation itself), then create the file if needed
            // and tag it into the current tag.
            let docs = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
                .join("Documents");
            let _ = std::fs::create_dir_all(&docs);
            let dialog = gtk::FileDialog::builder()
                .title("Save File")
                .modal(true)
                .initial_name("untitled.txt")
                .build();
            dialog.set_initial_folder(Some(&gio::File::for_path(&docs)));
            let ui2 = ui.clone();
            dialog.save(Some(&ui.window), None::<&gio::Cancellable>, move |result| {
                let Ok(file) = result else { return }; // dismissed
                let Some(path) = file.path() else { return };
                if !path.exists() {
                    if let Err(e) = std::fs::File::create(&path) {
                        toast(&ui2, &format!("Could not create file: {}", e));
                        return;
                    }
                }
                tag_paths_into(&ui2, &tag, &[path.to_string_lossy().to_string()]);
            });
        });
    }
    {
        let ui = ui.clone();
        refresh_btn.connect_clicked(move |_| refresh_all(&ui));
    }

    // Search: Enter matches the query against every tagged file's
    // name and tag names, client-side (see search.rs) — fuzzy for
    // plain text, regex when the query uses regex syntax. Esc
    // clears back to the browsed tag/dir. (The portal chooser keeps
    // its own boolean tag grammar; this box no longer uses it.)
    {
        let ui2 = ui.clone();
        ui.search.connect_activate(move |entry| {
            let ui = &ui2;
            let query = entry.text().to_string();
            if query.trim().is_empty() {
                return;
            }
            let t = std::time::Instant::now();
            let result = db::open_ro().and_then(|conn| db::all_files_with_tags(&conn));
            match result {
                Ok(rows) => {
                    let items: Vec<search::SearchItem> = rows
                        .into_iter()
                        .map(|(path, tags)| search::SearchItem::new(path, tags))
                        .collect();
                    let paths = search::run_search(&items, &query);
                    if timing_on() {
                        eprintln!(
                            "[patina-timing] search {:?} over {} files: {:?}",
                            query,
                            items.len(),
                            t.elapsed()
                        );
                    }
                    ui.searching.set(true);
                    ui.content_title.set_text(&format!(
                        "Results for '{}' — {} file{}",
                        query,
                        paths.len(),
                        if paths.len() == 1 { "" } else { "s" }
                    ));
                    fill_files(&ui, &paths);
                }
                Err(e) => toast(&ui, &e),
            }
        });
    }
    {
        let ui2 = ui.clone();
        ui.search.connect_stop_search(move |entry| {
            let ui = &ui2;
            entry.set_text("");
            let dir = ui.current_dir.borrow().clone();
            if let Some(dir) = dir {
                show_dir(&ui, dir);
            } else {
                let current = ui.current_tag.borrow().clone();
                show_tag(&ui, current);
            }
        });
    }
}

/// Yes/no confirmation using the same hand-rolled modal as the
/// prompts, so behavior is identical everywhere.
fn prompt_confirm(
    ui: &Rc<Ui>,
    title: &str,
    body: &str,
    ok_label: &str,
    on_ok: impl Fn() + 'static,
) {
    let dialog = gtk::Window::builder()
        .transient_for(&ui.window)
        .modal(true)
        .title(title)
        .default_width(380)
        .build();
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(18);
    vbox.set_margin_bottom(18);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);
    let label = gtk::Label::new(Some(body));
    label.set_wrap(true);
    label.set_halign(gtk::Align::Start);
    vbox.append(&label);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label(ok_label);
    ok.add_css_class("destructive-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    vbox.append(&buttons);
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
    layout.append(&header);
    layout.append(&vbox);
    dialog.set_child(Some(&layout));
    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    let d2 = dialog.clone();
    ok.connect_clicked(move |_| {
        d2.close();
        on_ok();
    });
    dialog.present();
}

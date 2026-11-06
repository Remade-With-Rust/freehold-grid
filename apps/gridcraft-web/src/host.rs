//! The `postMessage` bridge to a same-origin parent page (`?host=parent`), for pages that embed
//! GridCraft in an `<iframe>` (such as a Nextcloud app). Messages are plain objects with a `type`:
//!
//! - `gridcraft:ready` (to the parent): `{ version }`, the app is listening; send a file now.
//! - `gridcraft:open` (from the parent): `{ name, bytes }`, bytes an `ArrayBuffer` or
//!   `Uint8Array`. It opens like a workbook picked with File › Open or dropped on the window.
//! - `gridcraft:save` (to the parent): `{ name, bytes }` (a transferred `ArrayBuffer`) for every
//!   file GridCraft would otherwise download: Save and Save As (an .xlsx workbook) and Export
//!   as PDF. The parent stores it and reports failures itself. `saveAs: true` is a new file, never
//!   the one the parent sent. With `reason: "no-target"` it's a Save of a workbook opened with a
//!   password or imported, not a person's Save As: every such Save says so until the file is
//!   opened again. A snapshot carries no such marker.
//! - `gridcraft:dirty` (to the parent): `{ dirty }` whenever unsaved changes appear or go away.
//! - `gridcraft:failed` (to the parent): `{ error }` when the app couldn't start.
//! - `gridcraft:snapshot` (to the parent): `{ name, bytes }`, a recovery copy of a workbook with
//!   unsaved changes, while it stays dirty (`snapshot_pace`). It doesn't mark anything saved.
//! - `gridcraft:request-save` (from the parent): save as File › Save does; the file arrives as
//!   `gridcraft:save`.
//! - `gridcraft:open-url` (to the parent): `{ url }`, a link the user followed. A sandboxed frame
//!   can't open a window itself.
//! - `gridcraft:opened` (to the parent): `{ name, password? }`, a file the parent sent is open. With
//!   `password: true` it isn't yet: the tool's own prompt is showing, nothing is saved or copied to
//!   the parent, and a second `opened` follows if the file opens.
//! - `gridcraft:open-failed` (to the parent): `{ name, error, code? }`, a file couldn't be opened;
//!   `code` is `cancelled` when the person cancelled its password prompt. Nothing is saved or
//!   copied to the parent after this, until that file opens.
//! - `gridcraft:fonts-missing` (to the parent): `{ scripts }`, scripts the font pack couldn't supply.
//! - `gridcraft:print` (to the parent): `{ name, bytes }`, the PDF to print. A sandboxed frame
//!   can't show a PDF to print, so the app opens no print dialog of its own here.
//!
//! Only the parent window on the page's own origin is heard or answered. In host mode the page
//! starts with an empty workbook instead of a sample, and the parent guards leaving the page.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gridcraft_ui_egui::{Inbox, Services, SheetApp};

use crate::snapshot_pace::SnapshotPace;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

/// Saving one of these hands the whole workbook to the parent, which stores it: the workbook
/// counts as saved under that name, as it would after Save on the desktop.
const WORKBOOK_EXTS: &[&str] = &["xlsx"];

/// The longest user name taken from `?author=`.
const MAX_AUTHOR_CHARS: usize = 200;

#[derive(Clone)]
pub struct Bridge {
    window: web_sys::Window,
    parent: web_sys::Window,
    origin: String,
    /// Names of the files handed to the parent since the last frame.
    saved: Rc<RefCell<Vec<String>>>,
    /// The unsaved-changes state last reported to the parent.
    reported: Rc<Cell<Option<bool>>>,
    /// The parent asked for a save; the next frame does it.
    save_requested: Rc<Cell<bool>>,
    pace: Rc<RefCell<SnapshotPace>>,
    /// The active workbook's name, for the print job.
    print_name: Rc<RefCell<String>>,
    /// The file the parent sent: the first one any open reported on.
    host_file: Rc<RefCell<Option<String>>>,
    /// That file didn't open. What the app holds now isn't that file, so nothing goes back: a save
    /// or a recovery copy could replace the real one.
    open_failed: Rc<Cell<bool>>,
}

impl Bridge {
    /// `None` when the page isn't framed (there is no parent to talk to).
    pub fn new() -> Option<Self> {
        let window = web_sys::window()?;
        let parent = window.parent().ok().flatten()?;
        if js_sys::Object::is(&parent, &window) {
            return None;
        }
        let origin = window.location().origin().ok()?;
        Some(Self { window, parent, origin, saved: Rc::default(), reported: Rc::default(), save_requested: Rc::default(), pace: Rc::default(), print_name: Rc::default(), host_file: Rc::default(), open_failed: Rc::default() })
    }

    /// Send saved and exported files to the parent instead of downloading them, and hear files
    /// from it.
    pub fn connect(&self, services: &mut Services, inbox: Inbox, ctx: egui::Context) {
        self.listen(inbox, ctx);
        let bridge = self.clone();
        services.download = Some(Box::new(move |name: &str, bytes: &[u8]| {
            if let Err(e) = bridge.post_save(name, bytes, false, None) {
                log::error!("couldn't hand {name} to the page: {e}");
            }
        }));
        let bridge = self.clone();
        services.save_as = Some(Box::new(move |name: &str, bytes: &[u8]| {
            if let Err(e) = bridge.post_save(name, bytes, true, None) {
                log::error!("couldn't hand {name} to the page: {e}");
            }
        }));
        let bridge = self.clone();
        services.save_no_target = Some(Box::new(move |name: &str, bytes: &[u8]| {
            if let Err(e) = bridge.post_save(name, bytes, true, Some("no-target")) {
                log::error!("couldn't hand {name} to the page: {e}");
            }
        }));
        let bridge = self.clone();
        services.print = Some(Box::new(move |bytes: &[u8]| {
            if let Err(e) = bridge.post_print(bytes) {
                log::error!("couldn't hand the print job to the page: {e}");
            }
        }));
        let bridge = self.clone();
        services.on_open = Some(Box::new(move |name: &str, result: Result<(), &str>| {
            bridge.note_open(name, result.is_ok());
            match result {
                Ok(()) => bridge.send(&[("type", "gridcraft:opened".into()), ("name", name.into())]),
                Err(gridcraft_ui_egui::OPEN_PASSWORD) => bridge.send(&[("type", "gridcraft:opened".into()), ("name", name.into()), ("password", true.into())]),
                Err(gridcraft_ui_egui::OPEN_CANCELLED) => bridge.send(&[("type", "gridcraft:open-failed".into()), ("name", name.into()), ("error", "The password prompt was cancelled.".into()), ("code", "cancelled".into())]),
                Err(error) => bridge.send(&[("type", "gridcraft:open-failed".into()), ("name", name.into()), ("error", error.into())]),
            };
        }));
        let bridge = self.clone();
        services.open_url = Some(Box::new(move |url: &str| {
            if let gridcraft_engine::links::LinkKind::External(url) = gridcraft_engine::links::classify(url) {
                bridge.post_url(&url);
            }
        }));
    }

    /// `?author=`: the host's name for the user signs new notes and comments.
    pub fn set_author(app: &mut SheetApp, author: &str) {
        let author: String = author.trim().chars().take(MAX_AUTHOR_CHARS).collect();
        if !author.is_empty() {
            app.session.prefs.user_name = author;
        }
    }

    pub fn post_ready(&self) {
        self.send(&[("type", "gridcraft:ready".into()), ("version", env!("CARGO_PKG_VERSION").into())]);
    }

    pub fn post_failed(&self, error: &str) {
        self.send(&[("type", "gridcraft:failed".into()), ("error", error.into())]);
    }

    /// After each frame: a workbook handed to the parent this frame counts as saved under the
    /// name it was saved as, and the parent hears when unsaved changes appear or go away.
    pub fn sync(&self, app: &mut SheetApp) {
        let saved = std::mem::take(&mut *self.saved.borrow_mut());
        if let Some(name) = saved.iter().rev().find(|name| is_workbook(name))
            && let Some(doc) = app.session.active_mut()
        {
            doc.saved = doc.wb.clone();
            if doc.path.is_none() {
                doc.title = name.clone();
            }
        }
        let dirty = app.session.documents().iter().any(|d| d.is_dirty());
        if self.reported.get() != Some(dirty) && self.send(&[("type", "gridcraft:dirty".into()), ("dirty", dirty.into())]) {
            self.reported.set(Some(dirty));
        }
    }

    /// Each frame: a save the parent asked for, links, and a recovery copy when one is due.
    pub fn tick(&self, app: &mut SheetApp, ctx: &egui::Context) {
        if let Some(doc) = app.session.active() {
            *self.print_name.borrow_mut() = doc.display_title();
        }
        if self.save_requested.take() {
            app.run_or_alert("file.save", serde_json::json!({}));
        }
        self.forward_urls(ctx);
        let Some((edits, dirty)) = app
            .session
            .documents()
            .iter()
            .find(|d| d.is_dirty())
            .map(|d| (d.revision, true))
            .or_else(|| app.session.documents().first().map(|d| (d.revision, false)))
        else {
            return;
        };
        let now = js_sys::Date::now();
        let due = self.pace.borrow_mut().due(now, edits, dirty);
        if self.pace.borrow().waiting() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        if !due || self.open_failed.get() {
            return;
        }
        let Some(doc) = app.session.documents().iter().find(|d| d.is_dirty()) else { return };
        let name = doc.display_title();
        // A format that can't be written (an .xls) is copied as .xlsx, which keeps everything.
        let bytes = gridcraft_engine::io::save_bytes(&doc.wb, &name).or_else(|_| gridcraft_engine::io::save_bytes(&doc.wb, "recovery.xlsx"));
        let finished = js_sys::Date::now();
        self.pace.borrow_mut().taken(finished, finished - now);
        match bytes {
            Ok(bytes) => {
                let buffer = js_sys::Uint8Array::from(bytes.as_slice()).buffer();
                let sent = message(&[("type", "gridcraft:snapshot".into()), ("name", name.as_str().into()), ("bytes", buffer.clone().into())])
                    .is_some_and(|m| self.parent.post_message_with_transfer(&m, &self.origin, &js_sys::Array::of1(&buffer)).is_ok());
                if !sent {
                    log::error!("couldn't hand a recovery copy of {name} to the page");
                }
            }
            Err(e) => log::error!("no recovery copy of {name}: {e}"),
        }
    }

    /// Links can't open a window from a sandboxed frame, so they go to the parent.
    fn forward_urls(&self, ctx: &egui::Context) {
        let urls: Vec<String> = ctx.output_mut(|o| {
            let mut urls = Vec::new();
            o.commands.retain(|c| match c {
                egui::OutputCommand::OpenUrl(open) => {
                    urls.push(open.url.clone());
                    false
                }
                _ => true,
            });
            urls
        });
        for url in urls {
            self.post_url(&url);
        }
    }

    /// Scripts the font pack couldn't supply, so the host can say so. Text in them still opens.
    pub fn post_fonts_missing(&self, scripts: &[String]) {
        let scripts: js_sys::Array = scripts.iter().map(|s| wasm_bindgen::JsValue::from_str(s)).collect();
        self.send(&[("type", "gridcraft:fonts-missing".into()), ("scripts", scripts.into())]);
    }

    fn post_url(&self, url: &str) {
        self.send(&[("type", "gridcraft:open-url".into()), ("url", url.into())]);
    }

    /// The PDF to print goes to the parent: a sandboxed frame can't show a PDF to print.
    fn post_print(&self, bytes: &[u8]) -> Result<(), String> {
        let name = std::path::Path::new(self.print_name.borrow().as_str()).with_extension("pdf").to_string_lossy().to_string();
        let buffer = js_sys::Uint8Array::from(bytes).buffer();
        let message = message(&[("type", "gridcraft:print".into()), ("name", name.as_str().into()), ("bytes", buffer.clone().into())])
            .ok_or_else(|| "couldn't build the message".to_string())?;
        self.parent
            .post_message_with_transfer(&message, &self.origin, &js_sys::Array::of1(&buffer))
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))
    }

    /// Remembers whether the parent's file opened.
    fn note_open(&self, name: &str, opened: bool) {
        let mut host_file = self.host_file.borrow_mut();
        if host_file.get_or_insert_with(|| name.to_string()) == name {
            self.open_failed.set(!opened);
        }
    }

    fn post_save(&self, path: &str, bytes: &[u8], save_as: bool, reason: Option<&str>) -> Result<(), String> {
        if self.open_failed.get() {
            return Err("the file didn't open, so nothing is saved".to_string());
        }
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
        let buffer = js_sys::Uint8Array::from(bytes).buffer();
        let mut fields: Vec<(&str, wasm_bindgen::JsValue)> = vec![("type", "gridcraft:save".into()), ("name", name.as_str().into()), ("saveAs", save_as.into()), ("bytes", buffer.clone().into())];
        if let Some(reason) = reason {
            fields.push(("reason", reason.into()));
        }
        let message = message(&fields).ok_or_else(|| "couldn't build the message".to_string())?;
        self.parent
            .post_message_with_transfer(&message, &self.origin, &js_sys::Array::of1(&buffer))
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))?;
        self.saved.borrow_mut().push(name);
        Ok(())
    }

    fn listen(&self, inbox: Inbox, ctx: egui::Context) {
        let parent = self.parent.clone();
        let origin = self.origin.clone();
        let save_requested = self.save_requested.clone();
        let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            if event.origin() != origin || !event.source().is_some_and(|s| js_sys::Object::is(&s, &parent)) {
                return;
            }
            let data = event.data();
            let kind = string(&data, "type");
            if kind.as_deref() == Some("gridcraft:request-save") {
                save_requested.set(true);
                ctx.request_repaint();
                return;
            }
            if kind.as_deref() != Some("gridcraft:open") {
                return;
            }
            let name = string(&data, "name").filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Book.xlsx".to_string());
            let Some(bytes) = bytes(&data) else { return };
            inbox.lock().unwrap_or_else(|e| e.into_inner()).push((name, bytes));
            ctx.request_repaint();
        });
        if self.window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_ok() {
            // The listener lives as long as the page.
            on_message.forget();
        }
    }

    /// Post a message to the parent; false if it couldn't be sent.
    fn send(&self, fields: &[(&str, JsValue)]) -> bool {
        message(fields).is_some_and(|m| self.parent.post_message(&m, &self.origin).is_ok())
    }
}

fn is_workbook(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| WORKBOOK_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

fn message(fields: &[(&str, JsValue)]) -> Option<js_sys::Object> {
    let m = js_sys::Object::new();
    for (key, value) in fields {
        js_sys::Reflect::set(&m, &JsValue::from_str(key), value).ok()?;
    }
    Some(m)
}

fn string(data: &JsValue, key: &str) -> Option<String> {
    js_sys::Reflect::get(data, &JsValue::from_str(key)).ok()?.as_string()
}

/// `bytes` as an `ArrayBuffer` or `Uint8Array`.
fn bytes(data: &JsValue) -> Option<Vec<u8>> {
    let bytes = js_sys::Reflect::get(data, &JsValue::from_str("bytes")).ok()?;
    if let Some(array) = bytes.dyn_ref::<js_sys::Uint8Array>() {
        Some(array.to_vec())
    } else if bytes.is_instance_of::<js_sys::ArrayBuffer>() {
        Some(js_sys::Uint8Array::new(&bytes).to_vec())
    } else {
        None
    }
}

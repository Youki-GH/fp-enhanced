use super::{DANGER, FpApp, MUTED, WARNING};
use eframe::egui;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "avi", "webm", "ts", "mts", "m2ts", "mpg", "mpeg", "wmv", "flv",
    "3gp",
];

struct AndroidDirs {
    external: Option<PathBuf>,
    internal: Option<PathBuf>,
}

static DIRS: OnceLock<AndroidDirs> = OnceLock::new();
static APP: OnceLock<winit::platform::android::activity::AndroidApp> = OnceLock::new();

fn dirs() -> &'static AndroidDirs {
    DIRS.get_or_init(|| AndroidDirs {
        external: None,
        internal: None,
    })
}

/// Called once at startup from `android_main`, before the GUI starts.
pub fn init(app: &winit::platform::android::activity::AndroidApp) {
    let _ = DIRS.set(AndroidDirs {
        external: app.external_data_path(),
        internal: app.internal_data_path(),
    });
    let _ = APP.set(app.clone());
    if let Some(libdir) = native_lib_dir() {
        setup_ffmpeg_env(&libdir);
    }
}

/// The directory the APK's native libraries were extracted to. The loaded
/// `libffrp.so` mapping in `/proc/self/maps` names it.
fn native_lib_dir() -> Option<PathBuf> {
    let maps = fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        let path = line.split_whitespace().last()?;
        if path.ends_with("libffrp.so") {
            return Path::new(path).parent().map(Path::to_path_buf);
        }
    }
    None
}

/// Whether the app may read all of shared storage. Android 11+ needs the
/// "all files access" toggle; older releases use the storage permission.
fn storage_access() -> bool {
    use jni::{JavaVM, objects::JObject};
    let Some(app) = APP.get() else {
        return false;
    };
    let Ok(vm) = (unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut jni::sys::JavaVM) }) else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return false;
    };
    if winit::platform::android::activity::AndroidApp::sdk_version() >= 30 {
        let Ok(class) = env.find_class("android/os/Environment") else {
            return false;
        };
        let Ok(value) = env.call_static_method(class, "isExternalStorageManager", "()Z", &[])
        else {
            return false;
        };
        value.z().unwrap_or(false)
    } else {
        let activity = unsafe { JObject::from_raw(app.activity_as_ptr() as jni::sys::jobject) };
        let Ok(permission) = env.new_string("android.permission.READ_EXTERNAL_STORAGE") else {
            return false;
        };
        let Ok(value) = env.call_method(
            &activity,
            "checkSelfPermission",
            "(Ljava/lang/String;)I",
            &[(&permission).into()],
        ) else {
            return false;
        };
        value.i().unwrap_or(-1) == 0
    }
}

/// Opens the system screen where the user grants all-files access.
fn open_storage_settings() {
    use jni::{JavaVM, objects::JObject};
    let Some(app) = APP.get().cloned() else {
        return;
    };
    let inner = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let Ok(vm) = (unsafe { JavaVM::from_raw(inner.vm_as_ptr() as *mut jni::sys::JavaVM) })
        else {
            return;
        };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        let activity = unsafe { JObject::from_raw(inner.activity_as_ptr() as jni::sys::jobject) };
        if launch_settings(&mut env, &activity, true).is_none() {
            let _ = launch_settings(&mut env, &activity, false);
        }
    }));
}

fn launch_settings(
    env: &mut jni::JNIEnv,
    activity: &jni::objects::JObject,
    with_package: bool,
) -> Option<()> {
    let intent_class = env.find_class("android/content/Intent").ok()?;
    let action_name = if with_package {
        "android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION"
    } else {
        "android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION"
    };
    let action = env.new_string(action_name).ok()?;
    let mut intent = env
        .new_object(&intent_class, "(Ljava/lang/String;)V", &[(&action).into()])
        .ok()?;
    if with_package {
        let package = env
            .call_method(activity, "getPackageName", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        let package = jni::objects::JString::from(package);
        let package: String = env.get_string(&package).ok()?.into();
        let uri_string = env.new_string(format!("package:{package}")).ok()?;
        let uri_class = env.find_class("android/net/Uri").ok()?;
        let uri = env
            .call_static_method(
                uri_class,
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[(&uri_string).into()],
            )
            .ok()?
            .l()
            .ok()?;
        intent = env
            .call_method(
                &intent,
                "setData",
                "(Landroid/net/Uri;)Landroid/content/Intent;",
                &[(&uri).into()],
            )
            .ok()?
            .l()
            .ok()?;
    }
    env.call_method(
        activity,
        "startActivity",
        "(Landroid/content/Intent;)V",
        &[(&intent).into()],
    )
    .ok()?;
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return None;
    }
    Some(())
}

/// Copies an encoded sample into the shared Movies collection and opens it in
/// the default media player. Media players cannot read app-private files, and
/// Android 7+ rejects `file://` URIs, so the sample is handed over as a
/// MediaStore `content://` URI.
pub fn open_video(path: &Path) -> std::io::Result<()> {
    use jni::JavaVM;
    let Some(app) = APP.get() else {
        return Err(std::io::Error::other("Android activity is not available"));
    };
    if winit::platform::android::activity::AndroidApp::sdk_version() < 29 {
        return Err(std::io::Error::other(
            "opening media needs Android 10 or newer",
        ));
    }
    let bytes = fs::read(path)?;
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut jni::sys::JavaVM) }
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let result = open_video_jni(&mut env, app.activity_as_ptr(), &bytes, path);
    if result.is_err() {
        let throwable = env.exception_occurred().ok();
        let _ = env.exception_clear();
        if let Some(throwable) = throwable {
            let message = env
                .call_method(&throwable, "toString", "()Ljava/lang/String;", &[])
                .ok()
                .and_then(|value| value.l().ok())
                .and_then(|value| {
                    let value = jni::objects::JString::from(value);
                    env.get_string(&value).ok().map(String::from)
                });
            if let Some(message) = message {
                return Err(std::io::Error::other(message));
            }
        }
    }
    result.map_err(|error| std::io::Error::other(error.to_string()))
}

fn content_put(
    env: &mut jni::JNIEnv,
    values: &jni::objects::JObject,
    key: &str,
    value: &str,
) -> jni::errors::Result<()> {
    let key = env.new_string(key)?;
    let value = env.new_string(value)?;
    env.call_method(
        values,
        "put",
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[(&key).into(), (&value).into()],
    )?;
    Ok(())
}

fn open_video_jni(
    env: &mut jni::JNIEnv,
    activity_ptr: *mut std::ffi::c_void,
    bytes: &[u8],
    path: &Path,
) -> jni::errors::Result<()> {
    use jni::{
        errors::Error,
        objects::{JObject, JValue},
    };
    let activity = unsafe { JObject::from_raw(activity_ptr as jni::sys::jobject) };
    let resolver = env
        .call_method(
            &activity,
            "getContentResolver",
            "()Landroid/content/ContentResolver;",
            &[],
        )?
        .l()?;
    let values_class = env.find_class("android/content/ContentValues")?;
    let values = env.new_object(&values_class, "()V", &[])?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "fp-sample.mp4".into());
    content_put(env, &values, "_display_name", &name)?;
    content_put(env, &values, "mime_type", "video/mp4")?;
    content_put(env, &values, "relative_path", "Movies/fp")?;
    let media = env.find_class("android/provider/MediaStore$Video$Media")?;
    let collection =
        env.get_static_field(&media, "EXTERNAL_CONTENT_URI", "Landroid/net/Uri;")?
            .l()?;
    let uri = env
        .call_method(
            &resolver,
            "insert",
            "(Landroid/net/Uri;Landroid/content/ContentValues;)Landroid/net/Uri;",
            &[(&collection).into(), (&values).into()],
        )?
        .l()?;
    if uri.is_null() {
        return Err(Error::NullPtr("MediaStore insert"));
    }
    let stream = env
        .call_method(
            &resolver,
            "openOutputStream",
            "(Landroid/net/Uri;)Ljava/io/OutputStream;",
            &[(&uri).into()],
        )?
        .l()?;
    let array = env.byte_array_from_slice(bytes)?;
    env.call_method(&stream, "write", "([B)V", &[(&array).into()])?;
    env.call_method(&stream, "close", "()V", &[])?;

    let action = env.new_string("android.intent.action.VIEW")?;
    let intent_class = env.find_class("android/content/Intent")?;
    let intent = env.new_object(&intent_class, "(Ljava/lang/String;)V", &[(&action).into()])?;
    let mime = env.new_string("video/mp4")?;
    let intent = env
        .call_method(
            &intent,
            "setDataAndType",
            "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;",
            &[(&uri).into(), (&mime).into()],
        )?
        .l()?;
    env.call_method(
        &intent,
        "addFlags",
        "(I)Landroid/content/Intent;",
        &[JValue::Int(1)], // Intent.FLAG_GRANT_READ_URI_PERMISSION
    )?;
    env.call_method(
        &activity,
        "startActivity",
        "(Landroid/content/Intent;)V",
        &[(&intent).into()],
    )?;
    Ok(())
}

/// Prepend the APK's native library directory to the search paths so the
/// bundled `ffmpeg`/`ffprobe` are found as `ffmpeg`/`ffprobe` commands.
fn setup_ffmpeg_env(libdir: &Path) {
    // Shared storage (FUSE) rejects symlinks, so the launcher links live in
    // the app's internal directory.
    let bin = dirs()
        .internal
        .as_deref()
        .or(dirs().external.as_deref())
        .map(|base| base.join("bin"));
    if let Some(bin) = &bin {
        let _ = fs::create_dir_all(bin);
        for (name, lib) in [("ffmpeg", "libffmpeg.so"), ("ffprobe", "libffprobe.so")] {
            let target = libdir.join(lib);
            let link = bin.join(name);
            if target.exists() && fs::read_link(&link).ok().as_deref() != Some(target.as_path()) {
                let _ = fs::remove_file(&link);
                let _ = std::os::unix::fs::symlink(&target, &link);
            }
        }
    }
    let mut path = String::new();
    if let Some(bin) = &bin {
        path.push_str(&bin.display().to_string());
        path.push(':');
    }
    path.push_str(&libdir.display().to_string());
    if let Ok(existing) = std::env::var("PATH") {
        path.push(':');
        path.push_str(&existing);
    }
    let mut ld = libdir.display().to_string();
    if let Ok(existing) = std::env::var("LD_LIBRARY_PATH") {
        ld.push(':');
        ld.push_str(&existing);
    }
    // SAFETY: called once at startup, before the GUI or any worker thread exists.
    unsafe {
        std::env::set_var("PATH", path);
        std::env::set_var("LD_LIBRARY_PATH", ld);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Inputs,
    OutputDir,
}

struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
}

pub struct Browser {
    open: bool,
    mode: Mode,
    dir: PathBuf,
    entries: Vec<Entry>,
    error: String,
    selected: Vec<PathBuf>,
    pending_add: Vec<PathBuf>,
    pending_output: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Queue,
    Settings,
}

pub struct AndroidState {
    tab: Tab,
    browser: Option<Browser>,
    access: bool,
    access_checked: Option<std::time::Instant>,
}

impl AndroidState {
    pub fn new() -> Self {
        Self {
            tab: Tab::Queue,
            browser: None,
            access: false,
            access_checked: None,
        }
    }

    fn open(&mut self, mode: Mode) {
        self.access = storage_access();
        self.access_checked = Some(std::time::Instant::now());
        let mut roots: Vec<PathBuf> = Vec::new();
        for dir in [dirs().external.as_ref(), dirs().internal.as_ref()]
            .into_iter()
            .flatten()
        {
            roots.push(dir.clone());
        }
        if self.access {
            for shared in ["/sdcard/Download", "/sdcard/Movies", "/sdcard/DCIM"] {
                let path = PathBuf::from(shared);
                if fs::read_dir(&path).is_ok() {
                    roots.push(path);
                }
            }
        }
        let start = roots.first().cloned().unwrap_or_else(|| PathBuf::from("/"));
        let mut browser = Browser {
            open: true,
            mode,
            dir: start,
            entries: Vec::new(),
            error: String::new(),
            selected: Vec::new(),
            pending_add: Vec::new(),
            pending_output: None,
        };
        browser.reload();
        self.browser = Some(browser);
    }
}

impl Browser {
    fn reload(&mut self) {
        self.entries.clear();
        self.error.clear();
        match fs::read_dir(&self.dir) {
            Ok(read) => {
                for entry in read.flatten() {
                    let path = entry.path();
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    if !is_dir && (self.mode == Mode::OutputDir || !is_video(&path)) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    self.entries.push(Entry { name, path, is_dir });
                }
                self.entries.sort_by(|a, b| {
                    b.is_dir
                        .cmp(&a.is_dir)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
            }
            Err(error) => self.error = format!("cannot read {}: {error}", self.dir.display()),
        }
    }

    fn navigate(&mut self, dir: PathBuf) {
        self.dir = dir;
        self.selected.clear();
        self.reload();
    }

    fn title(&self) -> &'static str {
        match self.mode {
            Mode::Inputs => "Add videos",
            Mode::OutputDir => "Choose output folder",
        }
    }
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

impl FpApp {
    pub fn android_body(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("android_tabs").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let tab = |text: &str| egui::RichText::new(text).size(17.0);
                ui.selectable_value(&mut self.android.tab, Tab::Queue, tab("Queue"));
                ui.selectable_value(&mut self.android.tab, Tab::Settings, tab("Settings"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("+ Add").strong())
                                .min_size(egui::vec2(104.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.pick_files();
                    }
                });
            });
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show(ctx, |ui| match self.android.tab {
            Tab::Queue => self.queue(ui),
            Tab::Settings => {
                egui::ScrollArea::vertical().show(ui, |ui| self.settings(ui));
            }
        });
    }

    pub fn android_open_inputs(&mut self) {
        self.android.open(Mode::Inputs);
    }

    pub fn android_open_output_dir(&mut self) {
        self.android.open(Mode::OutputDir);
    }

    pub fn android_browser_window(&mut self, ctx: &egui::Context) {
        let now = std::time::Instant::now();
        if self
            .android
            .access_checked
            .is_none_or(|checked| now.duration_since(checked) >= std::time::Duration::from_secs(1))
        {
            self.android.access_checked = Some(now);
            let access = storage_access();
            if access != self.android.access {
                self.android.access = access;
                if let Some(browser) = self.android.browser.as_mut() {
                    browser.reload();
                }
            }
        }
        let access = self.android.access;
        let mut grant = false;
        let Some(browser) = self.android.browser.as_mut() else {
            return;
        };
        let mut open = browser.open;
        let mut close_requested = false;
        let mut navigate = None;
        let mut add: Vec<PathBuf> = Vec::new();
        let mut output: Option<PathBuf> = None;
        let title = browser.title();
        let screen = ctx.screen_rect();
        let width = (screen.width() - 16.0).clamp(280.0, 520.0);
        let list_height = (screen.height() - 340.0).max(180.0);
        egui::Window::new(title)
            .open(&mut open)
            .default_width(width)
            .max_width(width)
            .resizable(false)
            .show(ctx, |ui| {
                if !access {
                    ui.colored_label(
                        WARNING,
                        "Storage access is off: Movies, Downloads and DCIM stay hidden.",
                    );
                    if ui
                        .add(
                            egui::Button::new("Allow file access")
                                .min_size(egui::vec2(ui.available_width(), 48.0)),
                        )
                        .clicked()
                    {
                        grant = true;
                    }
                    ui.separator();
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(egui::Button::new("⬆ Up").min_size(egui::vec2(0.0, 44.0)))
                        .clicked()
                    {
                        if let Some(parent) = browser.dir.parent() {
                            navigate = Some(parent.to_path_buf());
                        }
                    }
                    for (label, root) in quick_roots(access) {
                        if ui
                            .add(egui::Button::new(label).min_size(egui::vec2(0.0, 44.0)))
                            .clicked()
                        {
                            navigate = Some(root);
                        }
                    }
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(browser.dir.display().to_string())
                            .small()
                            .color(MUTED),
                    )
                    .truncate(),
                );
                if !browser.error.is_empty() {
                    ui.colored_label(DANGER, &browser.error);
                }
                ui.separator();
                let mut clicked: Option<PathBuf> = None;
                egui::ScrollArea::vertical()
                    .max_height(list_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if browser.entries.is_empty() {
                            let text = if browser.mode == Mode::OutputDir {
                                "No folders here"
                            } else {
                                "No videos here"
                            };
                            ui.label(egui::RichText::new(text).color(MUTED));
                        }
                        let inputs = browser.mode == Mode::Inputs;
                        for entry in &browser.entries {
                            let size = egui::vec2(ui.available_width(), 48.0);
                            if entry.is_dir {
                                if ui
                                    .add_sized(size, egui::Button::new(format!("📁 {}", entry.name)))
                                    .clicked()
                                {
                                    navigate = Some(entry.path.clone());
                                }
                            } else if inputs {
                                let selected = browser.selected.contains(&entry.path);
                                if ui
                                    .add_sized(
                                        size,
                                        egui::SelectableLabel::new(selected, entry.name.as_str()),
                                    )
                                    .clicked()
                                {
                                    clicked = Some(entry.path.clone());
                                }
                            }
                        }
                        ui.add_space(16.0);
                    });
                if let Some(path) = clicked {
                    if let Some(index) = browser.selected.iter().position(|item| item == &path) {
                        browser.selected.remove(index);
                    } else {
                        browser.selected.push(path);
                    }
                }
                ui.separator();
                match browser.mode {
                    Mode::Inputs => {
                        let count = browser.selected.len();
                        let label = match count {
                            0 => "Add videos".to_string(),
                            1 => "Add 1 video".to_string(),
                            n => format!("Add {n} videos"),
                        };
                        if ui
                            .add_enabled(
                                count > 0,
                                egui::Button::new(label)
                                    .min_size(egui::vec2(ui.available_width(), 52.0)),
                            )
                            .clicked()
                        {
                            add = std::mem::take(&mut browser.selected);
                            close_requested = true;
                        }
                        if count > 0
                            && ui
                                .add(
                                    egui::Button::new("Clear selection")
                                        .min_size(egui::vec2(ui.available_width(), 44.0)),
                                )
                                .clicked()
                        {
                            browser.selected.clear();
                        }
                    }
                    Mode::OutputDir => {
                        if ui
                            .add(
                                egui::Button::new(format!(
                                    "Use this folder: {}",
                                    browser.dir.display()
                                ))
                                .min_size(egui::vec2(ui.available_width(), 52.0)),
                            )
                            .clicked()
                        {
                            output = Some(browser.dir.clone());
                            close_requested = true;
                        }
                    }
                }
            });
        if close_requested {
            open = false;
        }
        if let Some(browser) = self.android.browser.as_mut() {
            browser.open = open;
            if let Some(dir) = navigate {
                browser.navigate(dir);
            }
            browser.pending_add.extend(add);
            if output.is_some() {
                browser.pending_output = output;
            }
        }
        let (pending_add, pending_output, closed) = {
            let browser = self.android.browser.as_mut().unwrap();
            (
                std::mem::take(&mut browser.pending_add),
                browser.pending_output.take(),
                !browser.open,
            )
        };
        if !pending_add.is_empty() {
            self.add_paths(pending_add);
        }
        if let Some(path) = pending_output {
            self.output_dir = path.display().to_string();
        }
        if grant {
            open_storage_settings();
        }
        if closed {
            self.android.browser = None;
        }
    }
}

fn quick_roots(access: bool) -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    if let Some(dir) = &dirs().external {
        roots.push(("App storage", dir.clone()));
    }
    if let Some(dir) = &dirs().internal {
        roots.push(("Internal", dir.clone()));
    }
    if access {
        for (label, path) in [
            ("Downloads", "/sdcard/Download"),
            ("Movies", "/sdcard/Movies"),
            ("DCIM", "/sdcard/DCIM"),
        ] {
            let path = PathBuf::from(path);
            if fs::read_dir(&path).is_ok() {
                roots.push((label, path));
            }
        }
    }
    roots
}

pub(super) mod smb;

use super::{ACCENT, DANGER, FpApp, MUTED, choice_button, primary_button};
use eframe::egui;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

const SHARED_DIRS: [&str; 3] = ["/sdcard/Movies", "/sdcard/Download", "/sdcard/DCIM"];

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

/// Extra headroom kept free before deciding that a local copy is affordable.
pub(super) const LOW_STORAGE_MARGIN: u64 = 64 * 1024 * 1024;

/// Free bytes available to the app on its data/shared-storage volume.
pub(super) fn available_bytes() -> Option<u64> {
    [dirs().external.as_deref(), dirs().internal.as_deref()]
        .into_iter()
        .flatten()
        .find_map(free_bytes_at)
}

fn free_bytes_at(path: &Path) -> Option<u64> {
    use std::{
        ffi::CString,
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
    };
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: c_path is a valid NUL-terminated path and stats is writable.
    if unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs initialized the structure on success.
    let stats = unsafe { stats.assume_init() };
    let block = if stats.f_frsize > 0 {
        stats.f_frsize as u64
    } else {
        stats.f_bsize as u64
    };
    Some((stats.f_bavail as u64).saturating_mul(block))
}

/// Whether a write needing `required` bytes would leave the device too close
/// to full. Direct SMB processing avoids local input/output copies when this
/// is true.
pub(super) fn storage_too_low(required: u64) -> bool {
    let wanted = required.saturating_add(LOW_STORAGE_MARGIN);
    available_bytes().is_some_and(|available| available < wanted)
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

/// Configures edge-to-edge system bars with light icons on the dark UI.
fn configure_system_bars() {
    use jni::{
        JavaVM,
        objects::{JObject, JValue},
    };
    let Some(app) = APP.get() else {
        return;
    };
    let Ok(vm) = (unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut jni::sys::JavaVM) }) else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr() as jni::sys::jobject) };
    let Ok(window) = env
        .call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])
        .and_then(|value| value.l())
    else {
        return;
    };
    let Ok(decor) = env
        .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])
        .and_then(|value| value.l())
    else {
        return;
    };
    let color = 0xFF0B0D12u32 as i32;
    let _ = env.call_method(&window, "setStatusBarColor", "(I)V", &[JValue::Int(color)]);
    let _ = env.call_method(
        &window,
        "setNavigationBarColor",
        "(I)V",
        &[JValue::Int(color)],
    );
    let sdk = winit::platform::android::activity::AndroidApp::sdk_version();
    if sdk >= 30 {
        let _ = env.call_method(
            &window,
            "setDecorFitsSystemWindows",
            "(Z)V",
            &[JValue::Bool(0)],
        );
        if let Ok(controller) = env
            .call_method(
                &decor,
                "getWindowInsetsController",
                "()Landroid/view/WindowInsetsController;",
                &[],
            )
            .and_then(|value| value.l())
        {
            if !controller.is_null() {
                // Clear APPEARANCE_LIGHT_STATUS_BARS (8) and
                // APPEARANCE_LIGHT_NAVIGATION_BARS (16) for light icons.
                let _ = env.call_method(
                    &controller,
                    "setSystemBarsAppearance",
                    "(II)V",
                    &[JValue::Int(0), JValue::Int(0x08 | 0x10)],
                );
            }
        }
    } else if sdk >= 23 {
        let current = env
            .call_method(&decor, "getSystemUiVisibility", "()I", &[])
            .and_then(|value| value.i())
            .unwrap_or(0);
        // Edge-to-edge plus light icons: LAYOUT_STABLE | LAYOUT_FULLSCREEN |
        // LAYOUT_HIDE_NAVIGATION, without LIGHT_STATUS_BAR / LIGHT_NAVIGATION_BAR.
        let visibility = (current & !(0x2000 | 0x10)) | 0x100 | 0x400 | 0x200;
        let _ = env.call_method(
            &decor,
            "setSystemUiVisibility",
            "(I)V",
            &[JValue::Int(visibility)],
        );
    }
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn window_insets_px() -> InsetsPx {
    use jni::{
        JavaVM,
        objects::{JObject, JValue},
    };
    let Some(app) = APP.get() else {
        return InsetsPx::default();
    };
    let Ok(vm) = (unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut jni::sys::JavaVM) }) else {
        return InsetsPx::default();
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return InsetsPx::default();
    };
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr() as jni::sys::jobject) };
    let Ok(window) = env
        .call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])
        .and_then(|value| value.l())
    else {
        return InsetsPx::default();
    };
    let Ok(decor) = env
        .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])
        .and_then(|value| value.l())
    else {
        return InsetsPx::default();
    };
    let Ok(insets) = env
        .call_method(
            &decor,
            "getRootWindowInsets",
            "()Landroid/view/WindowInsets;",
            &[],
        )
        .and_then(|value| value.l())
    else {
        return InsetsPx::default();
    };
    if insets.is_null() {
        return InsetsPx::default();
    }
    let sdk = winit::platform::android::activity::AndroidApp::sdk_version();
    if sdk >= 30 {
        let Ok(types) = env.find_class("android/view/WindowInsets$Type") else {
            return InsetsPx::default();
        };
        let Ok(bars) = env
            .call_static_method(&types, "systemBars", "()I", &[])
            .and_then(|value| value.i())
        else {
            return InsetsPx::default();
        };
        let Ok(cutout) = env
            .call_static_method(&types, "displayCutout", "()I", &[])
            .and_then(|value| value.i())
        else {
            return InsetsPx::default();
        };
        let Ok(graphic) = env
            .call_method(
                &insets,
                "getInsets",
                "(I)Landroid/graphics/Insets;",
                &[JValue::Int(bars | cutout)],
            )
            .and_then(|value| value.l())
        else {
            return InsetsPx::default();
        };
        if graphic.is_null() {
            return InsetsPx::default();
        }
        let get = |env: &mut jni::JNIEnv, name: &str| {
            env.get_field(&graphic, name, "I")
                .ok()
                .and_then(|value| value.i().ok())
                .unwrap_or(0)
                .max(0)
        };
        InsetsPx {
            left: get(&mut env, "left"),
            top: get(&mut env, "top"),
            right: get(&mut env, "right"),
            bottom: get(&mut env, "bottom"),
        }
    } else {
        let get = |env: &mut jni::JNIEnv, name: &str| {
            env.call_method(&insets, name, "()I", &[])
                .ok()
                .and_then(|value| value.i().ok())
                .unwrap_or(0)
                .max(0)
        };
        InsetsPx {
            left: get(&mut env, "getSystemWindowInsetLeft"),
            top: get(&mut env, "getSystemWindowInsetTop"),
            right: get(&mut env, "getSystemWindowInsetRight"),
            bottom: get(&mut env, "getSystemWindowInsetBottom"),
        }
    }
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

/// Copies a video into the shared Movies collection and opens it in the
/// default media player. Media players cannot read app-private files, and
/// Android 7+ rejects `file://` URIs, so the file is handed over as a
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
    if !path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} does not exist", path.display()),
        ));
    }
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut jni::sys::JavaVM) }
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let result = open_video_jni(&mut env, app.activity_as_ptr(), path);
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
    let collection = env
        .get_static_field(&media, "EXTERNAL_CONTENT_URI", "Landroid/net/Uri;")?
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
    let path_string = env.new_string(path.to_string_lossy())?;
    let file_class = env.find_class("java/io/FileInputStream")?;
    let file = env.new_object(
        &file_class,
        "(Ljava/lang/String;)V",
        &[(&path_string).into()],
    )?;
    let buffer = env.new_byte_array(64 * 1024)?;
    loop {
        let read = env
            .call_method(&file, "read", "([B)I", &[(&buffer).into()])?
            .i()?;
        if read <= 0 {
            break;
        }
        env.call_method(
            &stream,
            "write",
            "([BII)V",
            &[(&buffer).into(), JValue::Int(0), JValue::Int(read)],
        )?;
    }
    env.call_method(&file, "close", "()V", &[])?;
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

#[derive(Clone, Copy, Default)]
struct InsetsPx {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl InsetsPx {
    fn is_zero(self) -> bool {
        self.left == 0 && self.top == 0 && self.right == 0 && self.bottom == 0
    }
}

#[derive(Clone, Copy, Default)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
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
    mode: Mode,
    dir: PathBuf,
    entries: Vec<Entry>,
    error: String,
    selected: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Queue,
    Settings,
}

pub struct AndroidState {
    tab: Tab,
    browser: Option<Browser>,
    smb: smb::SmbState,
    access: bool,
    access_checked: Option<Instant>,
    insets: Insets,
    insets_px: InsetsPx,
    insets_key: Option<(egui::Vec2, f32)>,
}

impl AndroidState {
    pub fn new() -> Self {
        Self {
            tab: Tab::Queue,
            browser: None,
            smb: smb::SmbState::new(),
            access: false,
            access_checked: None,
            insets: Insets::default(),
            insets_px: InsetsPx::default(),
            insets_key: None,
        }
    }

    pub fn show_queue(&mut self) {
        self.tab = Tab::Queue;
    }

    pub fn insets(&self) -> Insets {
        self.insets
    }

    pub fn refresh_insets(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point().max(0.1);
        let key = (ctx.screen_rect().size(), ppp);
        if self.insets_key != Some(key) || self.insets_px.is_zero() {
            configure_system_bars();
            self.insets_px = window_insets_px();
            self.insets_key = Some(key);
        }
        self.insets = Insets {
            left: self.insets_px.left as f32 / ppp,
            top: self.insets_px.top as f32 / ppp,
            right: self.insets_px.right as f32 / ppp,
            bottom: self.insets_px.bottom as f32 / ppp,
        };
    }

    fn open(&mut self, mode: Mode) {
        self.access = storage_access();
        self.access_checked = Some(Instant::now());
        let mut roots: Vec<PathBuf> = Vec::new();
        if self.access {
            for shared in SHARED_DIRS.iter().map(PathBuf::from) {
                if fs::read_dir(&shared).is_ok() {
                    roots.push(shared);
                }
            }
        }
        for dir in [dirs().external.as_ref(), dirs().internal.as_ref()]
            .into_iter()
            .flatten()
        {
            roots.push(dir.clone());
        }
        let start = roots.first().cloned().unwrap_or_else(|| PathBuf::from("/"));
        let mut browser = Browser {
            mode,
            dir: start,
            entries: Vec::new(),
            error: String::new(),
            selected: Vec::new(),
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
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let path = entry.path();
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    if !is_dir && (self.mode == Mode::OutputDir || !is_video(&path)) {
                        continue;
                    }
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
        self.android.refresh_insets(ctx);
        self.android_smb_poll();
        let insets = self.android.insets();
        if self.android.smb.is_open() {
            self.android_smb_screen(ctx);
            return;
        }
        if self.android.browser.is_some() {
            self.android_browser_screen(ctx);
            return;
        }
        egui::TopBottomPanel::top("android_tabs").show(ctx, |ui| {
            ui.add_space(6.0 + insets.top);
            ui.horizontal(|ui| {
                if insets.left > 0.0 {
                    ui.add_space(insets.left);
                }
                ui.label(egui::RichText::new("fp").size(24.0).strong().color(ACCENT));
                if choice_button(ui, self.android.tab == Tab::Queue, "Queue", 0.0).clicked() {
                    self.android.tab = Tab::Queue;
                }
                if choice_button(ui, self.android.tab == Tab::Settings, "Settings", 0.0).clicked() {
                    self.android.tab = Tab::Settings;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if insets.right > 0.0 {
                        ui.add_space(insets.right);
                    }
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("+ Add").strong())
                                .min_size(egui::vec2(0.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.pick_files();
                    }
                });
            });
            ui.add_space(6.0);
        });
        self.footer(ctx);
        egui::CentralPanel::default().show(ctx, |ui| match self.android.tab {
            Tab::Queue => self.queue(ui),
            Tab::Settings => {
                egui::ScrollArea::vertical()
                    .id_salt("android_settings_scroll")
                    .show(ui, |ui| self.settings(ui));
            }
        });
    }

    pub fn android_open_inputs(&mut self) {
        self.android.open(Mode::Inputs);
    }

    pub fn android_open_output_dir(&mut self) {
        self.android.open(Mode::OutputDir);
    }

    fn android_browser_screen(&mut self, ctx: &egui::Context) {
        let insets = self.android.insets();
        let now = Instant::now();
        if self
            .android
            .access_checked
            .is_none_or(|checked| now.duration_since(checked) >= Duration::from_secs(1))
        {
            self.android.access_checked = Some(now);
            let checked = storage_access();
            if checked != self.android.access {
                self.android.access = checked;
                if let Some(browser) = self.android.browser.as_mut() {
                    let app_dir = dirs().external.as_deref() == Some(browser.dir.as_path())
                        || dirs().internal.as_deref() == Some(browser.dir.as_path());
                    if checked && app_dir {
                        if let Some(shared) = SHARED_DIRS
                            .iter()
                            .map(PathBuf::from)
                            .find(|path| fs::read_dir(path).is_ok())
                        {
                            browser.navigate(shared);
                        } else {
                            browser.reload();
                        }
                    } else {
                        browser.reload();
                    }
                }
            }
        }

        let access = self.android.access;
        if !access {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let mut back = false;
        let mut grant = false;
        let mut add_clicked = false;
        let mut clear_selection = false;
        let mut navigate: Option<PathBuf> = None;
        let mut clicked_file: Option<PathBuf> = None;
        let mut confirm_output: Option<PathBuf> = None;
        let mut connect_smb = false;
        {
            let Some(browser) = self.android.browser.as_ref() else {
                return;
            };
            let mode = browser.mode;
            let title = browser.title();
            let current_dir = browser.dir.clone();
            let selected_count = browser.selected.len();

            egui::TopBottomPanel::top("android_browser_top").show(ctx, |ui| {
                ui.add_space(6.0 + insets.top);
                ui.horizontal(|ui| {
                    if insets.left > 0.0 {
                        ui.add_space(insets.left);
                    }
                    if ui
                        .add(egui::Button::new("Back").min_size(egui::vec2(0.0, 48.0)))
                        .clicked()
                    {
                        back = true;
                    }
                    ui.label(egui::RichText::new(title).strong().size(18.0));
                });
                ui.add_space(6.0);
            });

            egui::TopBottomPanel::bottom("android_browser_actions").show(ctx, |ui| {
                ui.add_space(8.0);
                match mode {
                    Mode::Inputs => {
                        ui.horizontal(|ui| {
                            let text = match selected_count {
                                0 => "No videos selected".to_string(),
                                1 => "1 video selected".to_string(),
                                n => format!("{n} videos selected"),
                            };
                            let color = if selected_count > 0 { ACCENT } else { MUTED };
                            ui.label(egui::RichText::new(text).color(color));
                            if selected_count > 0 {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new("Clear")
                                                    .min_size(egui::vec2(0.0, 44.0)),
                                            )
                                            .clicked()
                                        {
                                            clear_selection = true;
                                        }
                                    },
                                );
                            }
                        });
                        ui.add_space(4.0);
                        let label = match selected_count {
                            0 => "Select videos above".to_string(),
                            1 => "Add 1 video".to_string(),
                            n => format!("Add {n} videos"),
                        };
                        if primary_button(ui, selected_count > 0, &label, 52.0).clicked() {
                            add_clicked = true;
                        }
                    }
                    Mode::OutputDir => {
                        if primary_button(ui, true, "Use this folder", 52.0).clicked() {
                            confirm_output = Some(current_dir.clone());
                        }
                    }
                }
                ui.add_space(8.0 + insets.bottom);
            });

            egui::CentralPanel::default().show(ctx, |ui| {
                if !access {
                    egui::Frame::NONE
                        .fill(ui.visuals().faint_bg_color)
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Shared folders need file access").strong());
                            ui.label(
                                egui::RichText::new(
                                    "Allow access to browse Movies, Downloads and DCIM. App storage is always available.",
                                )
                                .small()
                                .color(MUTED),
                            );
                            ui.add_space(6.0);
                            if primary_button(ui, true, "Allow file access", 48.0).clicked() {
                                grant = true;
                            }
                        });
                    ui.add_space(8.0);
                }
                ui.horizontal_wrapped(|ui| {
                    let up = egui::Button::new("Up").min_size(egui::vec2(0.0, 44.0));
                    if ui.add_enabled(browser.dir.parent().is_some(), up).clicked() {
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
                ui.add_space(4.0);
                let width = ui.available_width();
                ui.vertical_centered(|ui| {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Connect to SMB...").strong())
                                .min_size(egui::vec2(width, 44.0)),
                        )
                        .clicked()
                    {
                        connect_smb = true;
                    }
                });
                ui.add_space(4.0);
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
                egui::ScrollArea::vertical()
                    .id_salt("android_browser_list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if browser.entries.is_empty() {
                            ui.add_space(12.0);
                            let text = if mode == Mode::OutputDir {
                                "No folders here"
                            } else {
                                "No videos in this folder"
                            };
                            ui.label(egui::RichText::new(text).color(MUTED));
                            let hint = if mode == Mode::OutputDir {
                                "Tap “Use this folder” to save here, or Connect to SMB to upload to a share."
                            } else if access {
                                "Try Movies, Downloads or DCIM above, App storage, or Connect to SMB."
                            } else {
                                "Open App storage, allow file access, or Connect to SMB."
                            };
                            ui.label(egui::RichText::new(hint).small().color(MUTED));
                        }
                        let inputs = mode == Mode::Inputs;
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            for entry in &browser.entries {
                                let row_size = egui::vec2(ui.available_width(), 56.0);
                                let selected =
                                    !entry.is_dir && browser.selected.contains(&entry.path);
                                let label = if entry.is_dir {
                                    format!("{}/", entry.name)
                                } else {
                                    entry.name.clone()
                                };
                                let text = if selected {
                                    egui::RichText::new(label).color(egui::Color32::WHITE)
                                } else {
                                    egui::RichText::new(label)
                                };
                                let row = ui
                                    .allocate_ui_with_layout(
                                        row_size,
                                        egui::Layout::left_to_right(egui::Align::Center)
                                            .with_main_align(egui::Align::Min),
                                        |ui| {
                                            ui.add(
                                                egui::Button::new(text)
                                                    .selected(selected)
                                                    .corner_radius(6.0)
                                                    .truncate()
                                                    .min_size(row_size),
                                            )
                                        },
                                    )
                                    .inner;
                                if row.clicked() {
                                    if entry.is_dir {
                                        navigate = Some(entry.path.clone());
                                    } else if inputs {
                                        clicked_file = Some(entry.path.clone());
                                    }
                                }
                            }
                        });
                        ui.add_space(12.0);
                    });
            });
        }

        if back {
            self.android.browser = None;
            return;
        }
        if connect_smb {
            let mode = self
                .android
                .browser
                .as_ref()
                .map(|browser| browser.mode)
                .unwrap_or(Mode::Inputs);
            self.android.smb.open(mode);
            ctx.request_repaint();
            return;
        }
        if grant {
            open_storage_settings();
        }
        if let Some(browser) = self.android.browser.as_mut() {
            if clear_selection {
                browser.selected.clear();
            }
            if let Some(path) = clicked_file {
                if let Some(index) = browser.selected.iter().position(|item| item == &path) {
                    browser.selected.remove(index);
                } else {
                    browser.selected.push(path);
                }
            }
            if let Some(dir) = navigate {
                browser.navigate(dir);
            }
        }
        if add_clicked {
            if let Some(browser) = self.android.browser.take() {
                if browser.selected.is_empty() {
                    self.android.browser = Some(browser);
                } else {
                    self.add_paths(browser.selected);
                    self.android.tab = Tab::Queue;
                }
            }
            return;
        }
        if let Some(path) = confirm_output {
            self.output_dir = path.display().to_string();
            self.android.smb.clear_output();
            self.android.browser = None;
            self.android.tab = Tab::Settings;
        }
    }
}

 fn quick_roots(access: bool) -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    if access {
        for (label, path) in [
            ("Downloads", SHARED_DIRS[1]),
            ("Movies", SHARED_DIRS[0]),
            ("DCIM", SHARED_DIRS[2]),
        ] {
            let path = PathBuf::from(path);
            if fs::read_dir(&path).is_ok() {
                roots.push((label, path));
            }
        }
    }
    if let Some(dir) = &dirs().external {
        roots.push(("App storage", dir.clone()));
    }
    if let Some(dir) = &dirs().internal {
        roots.push(("Internal", dir.clone()));
    }
    roots
}

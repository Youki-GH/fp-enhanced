pub mod cli;
mod commands;
mod error;
mod ffmpeg;
mod gui;
mod planner;
mod probe;
mod ui;

/// Entry point loaded by Android's `NativeActivity` from the `cdylib`.
#[cfg(target_os = "android")]
#[allow(improper_ctypes_definitions)]
#[unsafe(no_mangle)]
pub extern "C" fn android_main(app: winit::platform::android::activity::AndroidApp) {
    gui::run_android(app);
}

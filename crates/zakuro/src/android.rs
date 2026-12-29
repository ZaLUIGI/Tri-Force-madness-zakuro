//! the way in on Android, where the system hands the program its window and folders instead of a command line

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use jni::objects::JObject;
use jni::{jni_sig, jni_str, JValue, JavaVM};

pub use winit::platform::android::activity::{ndk_sys, AndroidApp};
use winit::platform::android::activity::WindowManagerFlags;
use winit::platform::android::EventLoopBuilderExtAndroid;

use crate::{cli, report, run_options, EventLoop, GameOverlay};

/// runs the game in the app's shared folder, or the library while there's none, w/ an overlay over it
pub fn run(app: AndroidApp, overlay: Box<dyn GameOverlay>) {
    report::init();
    let (Some(own), Some(shared), Ok(mut options)) = (app.internal_data_path(), app.external_data_path(), cli::parse()) else {
        log::error!("the app has no folders to run from");
        return;
    };
    app.set_window_flags(WindowManagerFlags::FULLSCREEN | WindowManagerFlags::KEEP_SCREEN_ON, WindowManagerFlags::empty());
    hide_bars(&app);
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    if let Err(error) = take_libraries(&shared, &own) {
        log::warn!("could not take in the recompiled code, {error}");
    }
    options.rom = files(&shared, "cci").into_iter().next().map(text);
    options.games = Some(text(shared));
    options.recompiled = Some(text(own.clone()));
    options.settings = Some(text(own.join("settings.toml")));
    options.data = Some(text(own));
    run_options(options, None, Some(overlay), || EventLoop::builder().with_android_app(app).build());
}

/// hides the system's bars, a swipe from the edge shows them for a moment
fn hide_bars(app: &AndroidApp) {
    const TRANSIENT_BY_SWIPE: i32 = 2;
    let held = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        // safe bc the app keeps both the VM and its activity alive
        let vm = unsafe { JavaVM::from_raw(held.vm_as_ptr().cast()) };
        let hidden = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let activity = unsafe { JObject::from_raw(env, held.activity_as_ptr().cast()) };
            let window = env.call_method(&activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?.l()?;
            let bars = env.call_method(&window, jni_str!("getInsetsController"), jni_sig!("()Landroid/view/WindowInsetsController;"), &[])?.l()?;
            let kinds = env.call_static_method(jni_str!("android/view/WindowInsets$Type"), jni_str!("systemBars"), jni_sig!("()I"), &[])?.i()?;
            env.call_method(&bars, jni_str!("setSystemBarsBehavior"), jni_sig!("(I)V"), &[JValue::Int(TRANSIENT_BY_SWIPE)])?;
            env.call_method(&bars, jni_str!("hide"), jni_sig!("(I)V"), &[JValue::Int(kinds)])?;
            Ok(())
        });
        if let Err(error) = hidden {
            log::warn!("could not hide the system's bars, {error}");
        }
    }));
}

/// moves recompiled code out of the shared folder, the system only loads code out of the app's own
fn take_libraries(shared: &Path, own: &Path) -> std::io::Result<()> {
    for library in files(shared, "so") {
        let Some(name) = library.file_name() else { continue };
        // under another name till it's whole
        let partial = own.join("library.partial");
        std::fs::copy(&library, &partial)?;
        std::fs::rename(&partial, own.join(name))?;
        std::fs::remove_file(&library)?;
    }
    Ok(())
}

fn files(folder: &Path, extension: &str) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path());
    entries.filter(|path| path.extension().and_then(OsStr::to_str) == Some(extension)).collect()
}

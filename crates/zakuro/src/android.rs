//! the way in on Android, where the system hands the program its window and folders instead of a command line

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub use winit::platform::android::activity::AndroidApp;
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
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    if let Err(error) = take_libraries(&shared, &own) {
        log::warn!("could not take in the recompiled code, {error}");
    }
    options.rom = files(&shared, "cci").into_iter().next().map(text);
    options.recompiled = Some(text(own.clone()));
    options.settings = Some(text(own.join("settings.toml")));
    options.data = Some(text(own));
    run_options(options, None, Some(overlay), || EventLoop::builder().with_android_app(app).build());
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

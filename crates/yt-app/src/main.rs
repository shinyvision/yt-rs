//! yt-rs: a fast native YouTube client for the desktop, moddable with Lua.

// No console window beside the app on Windows (debug builds keep it, for
// the log).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod channels;
mod commands;
mod downloads;
mod ext;
mod images;
mod lists;
mod media_controls;
mod playback;
mod player;
mod playlists;
mod plugins;
mod runtime;
mod search;
mod settings;
mod social;
mod tracker;
mod ui;

use adw::prelude::*;

fn main() -> gtk::glib::ExitCode {
    // glibc gives each thread that allocates an arena of its own, which
    // keeps what it freed; mpv's, tokio's and GTK's threads made that a
    // few dozen megabytes. Two arenas cost no speed here (measured with
    // tests/e2e/memory: about 6 % less memory). Set before threads exist.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: no other threads exist yet; mallopt only tunes the allocator.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    if std::env::var_os("GSK_RENDERER").is_none() {
        // GTK needs DirectComposition to present GPU-rendered frames on Windows.
        #[cfg(windows)]
        {
            let mut gdk_debug = std::env::var_os("GDK_DEBUG").unwrap_or_default();
            if !gdk_debug.is_empty() {
                gdk_debug.push(",");
            }
            gdk_debug.push("dcomp");
            // SAFETY: no other threads exist yet.
            unsafe {
                std::env::set_var("GDK_DEBUG", gdk_debug);
                std::env::set_var("GSK_RENDERER", "vulkan");
            }
        }
        // OpenGL shares mpv's textures directly on the other platforms.
        #[cfg(not(windows))]
        // SAFETY: no other threads exist yet.
        unsafe {
            std::env::set_var("GSK_RENDERER", "gl");
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("YT_RS_LOG")
                .unwrap_or_else(|_| "warn,yt_app=info,yt_core=info".into()),
        )
        .init();

    // One window per profile: a second launch focuses the running app, but a
    // separate profile (YT_RS_CONFIG_DIR) runs as its own instance.
    let flags = if std::env::var_os("YT_RS_CONFIG_DIR").is_some() {
        gtk::gio::ApplicationFlags::NON_UNIQUE
    } else {
        gtk::gio::ApplicationFlags::default()
    };
    // Another ID (and so window class) lets window-manager rules tell an
    // instance apart, e.g. a test run's.
    let app_id = std::env::var("YT_RS_APP_ID").unwrap_or_else(|_| app::APP_ID.to_owned());
    let application = adw::Application::builder()
        .application_id(app_id)
        .flags(flags)
        .build();
    application.connect_activate(|application| {
        if let Some(window) = application.active_window() {
            window.present();
            return;
        }
        if let Err(e) = app::App::start(application) {
            tracing::error!("{e:#}");
            eprintln!("yt-rs: {e:#}");
            application.quit();
        }
    });
    application.connect_shutdown(|_| app::shutdown());
    let exit = application.run();
    // Idempotent safeguard in case GTK exits without firing shutdown.
    app::shutdown();
    exit
}

// Shortwave - main.rs
// Copyright (C) 2021-2026  Felix Häcker <haeckerfelix@gnome.org>
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

// Hide console window on Windows for release builds
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[macro_use]
extern crate log;
extern crate pretty_env_logger;
#[macro_use]
extern crate serde_derive;
#[macro_use]
extern crate diesel;
#[macro_use]
extern crate strum_macros;

mod api;
mod audio;
mod database;
mod device;
mod settings;
mod ui;
mod utils;

mod app;
mod config;
mod path;

use gettextrs::*;
use gtk::{gio, glib};

use crate::app::SwApplication;

fn main() -> glib::ExitCode {
    // SAFETY: This runs before GTK, GStreamer or any other code that could
    // spawn threads is initialized.
    unsafe {
        if std::env::var_os("GST_ICY_TAG_ENCODING").is_none() {
            std::env::set_var("GST_ICY_TAG_ENCODING", "ISO-8859-1");
        }
    }

    // Initialize logger
    pretty_env_logger::init();

    // Initialize paths
    path::init().expect("Unable to create paths.");

    // Register Adwaita fonts on macOS/Windows
    #[cfg(target_os = "macos")]
    utils::register_coretext_fonts();
    #[cfg(windows)]
    utils::register_pango_fonts();

    // Initialize GTK
    gtk::init().unwrap_or_else(|_| panic!("Failed to initialize GTK."));

    // Initialize Gstreamer
    gstreamer::init().expect("Failed to initialize Gstreamer");

    // Platform specific settings overwrites
    #[cfg(target_os = "macos")]
    if let Some(settings) = gtk::Settings::default() {
        // Defaults to "false" which makes the volume slider unusable
        settings.set_gtk_primary_button_warps_slider(true);
        // Match Linux font size (macOS defaults to 72 DPI, vs Linux 96 DPI)
        settings.set_gtk_xft_dpi(96 * 1024);
        settings.set_gtk_font_name(Some("Adwaita Sans 11"));
    }

    #[cfg(windows)]
    {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_font_name(Some("Adwaita Sans Text,Segoe UI 11"));
            // Automatic mode results in blurry text on Windows with Adwaita Sans
            settings.set_gtk_font_rendering(gtk::FontRendering::Manual);
        }

        // Associate running process with the start menu shortcut
        // See: https://learn.microsoft.com/en-us/windows/win32/shell/appids
        // TODO: Drop when https://gitlab.gnome.org/GNOME/glib/-/merge_requests/5332 is available
        if let Err(err) = unsafe {
            windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                &windows::core::HSTRING::from(*config::APP_ID),
            )
        } {
            warn!("Unable to set AppUserModelID: {err}");
        }
    }

    // Initialize variables
    glib::set_application_name(*config::NAME);
    gtk::Window::set_default_icon_name(*config::APP_ID);

    // Setup translations
    bindtextdomain(*config::PKGNAME, &*config::LOCALEDIR).unwrap();
    bind_textdomain_codeset(*config::PKGNAME, "UTF-8").unwrap();
    textdomain(*config::PKGNAME).unwrap();
    unsafe {
        setlocale(LocaleCategory::LcAll, "");
    }

    // Load app resources
    let path = config::DATADIR
        .join(*config::PKGNAME)
        .join(format!("{}.gresource", *config::APP_ID));
    let res = gio::Resource::load(&path).expect("Could not load resources");
    gio::resources_register(&res);

    // Run app itself
    SwApplication::run()
}

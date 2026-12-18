//! Bare - En markdown-nettleser med fokus på personvern
//!
//! Hovedmodul som starter Tauri-applikasjonen og registrerer commands.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod bookmarks;
mod commands;
mod converter;
mod fetcher;
mod gemini;
mod gemtext;
mod gopher;
mod gophermap;
mod markdown;
mod mutex;
mod pipeline;
mod settings;

use log::info;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::init();

    // Reqwest bruker prosessens TLS-leverandør med rustls-no-provider.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Kunne ikke installere rustls crypto provider");

    info!("Starting Bare browser");

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::get_app_version,
            commands::new_window,
            commands::close_window,
            commands::render_markdown,
            commands::open_file,
            commands::get_welcome_content,
            commands::fetch_url,
            commands::convert_url,
            commands::resolve_url,
            // Bokmerker
            commands::get_bookmarks,
            commands::add_bookmark,
            commands::remove_bookmark,
            commands::is_bookmarked,
            // Innstillinger
            commands::get_settings,
            commands::update_settings,
            commands::zoom_in,
            commands::zoom_out,
            commands::zoom_reset,
            // Gemini
            commands::fetch_gemini,
            commands::submit_gemini_input,
            commands::resolve_gemini_url,
            // Gopher
            commands::fetch_gopher,
            commands::gopher_search,
            commands::resolve_gopher_url,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

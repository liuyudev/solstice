mod app;
mod backend;
mod commands;
mod config_finder;
mod discovery;
mod dsh;
mod error;
mod events;
mod handoff;
mod models;
mod probe;
mod probe_cache;
mod protocol;
pub mod repair;
mod runtime;
mod runtime_download;
mod server;
mod sync;

use app::AppState;
use std::sync::Arc;
use tauri::{
    Emitter, Manager, RunEvent,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
};
use tauri_plugin_autostart::ManagerExt;

pub fn run() {
    let state = Arc::new(AppState::new().expect("failed to initialize Solstice state"));

    tauri::Builder::default()
        .manage(Arc::clone(&state))
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .args(["--hidden"])
                .build(),
        )
        .setup(move |app| {
            let autostart_enabled = std::env::var("SOLSTICE_AUTOSTART")
                .map(|value| value != "0" && value != "false")
                .unwrap_or(cfg!(windows));
            if autostart_enabled {
                if let Err(error) = app.autolaunch().enable() {
                    eprintln!("Solstice autostart enable failed: {error}");
                }
            } else if let Err(error) = app.autolaunch().disable() {
                eprintln!("Solstice autostart disable failed: {error}");
            }

            let runtime_state = Arc::clone(&state);
            let runtime_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                runtime::bootstrap(Arc::clone(&runtime_state)).await;
                runtime_state.publish(&runtime_app);
            });
            let server_state = Arc::clone(&state);
            tauri::async_runtime::spawn(async move {
                if let Err(error) = server::start(server_state.clone()).await {
                    let mut status = server_state.status.write();
                    status.phase = "error".into();
                    status.message = format!("本机转发口启动失败：{error}");
                    status.updated_at = crate::models::now();
                }
            });

            let open = MenuItem::with_id(app, "open", "打开控制面板", true, None::<&str>)?;
            let refresh =
                MenuItem::with_id(app, "refresh", "重新扫描免费模型", true, None::<&str>)?;
            let probe = MenuItem::with_id(app, "probe", "检测全部模型", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Solstice", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &refresh, &probe, &separator, &quit])?;

            let exit_state = Arc::clone(&state);
            let mut tray = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("Solstice")
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "refresh" => {
                        let _ = app.emit("tray-action", "refresh");
                    }
                    "probe" => {
                        let _ = app.emit("tray-action", "probe");
                    }
                    "quit" => {
                        exit_state.shutdown_cleanup();
                        app.exit(0);
                    }
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::get_forward_secret,
            commands::refresh_models,
            commands::probe_models,
            commands::select_model,
            commands::import_models,
            commands::set_target,
            commands::set_system_proxy,
            commands::restart_service,
            commands::quit_app
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building Solstice")
        .run(|app, event| {
            if let RunEvent::ExitRequested { .. } = event {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    state.shutdown_cleanup();
                }
            }
        });
}

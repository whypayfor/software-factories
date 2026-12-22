#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Windows desktop shell for Software Factories.

mod credentials;
mod navigation;
mod paths;

use std::{
    fs::File,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use sf_desktop_core::{DesktopProxy, InstanceList, ProxyConfig, RunningProxy, ShutdownHandle};
use tauri::{
    Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent, path::BaseDirectory,
    webview::NewWindowResponse,
};

use crate::{
    credentials::KeyringCredentialStore,
    navigation::{NavigationAction, navigation_action, open_external},
    paths::{instances_path, log_path},
};

const WINDOW_LABEL: &str = "main";
const WINDOW_TITLE: &str = "Factories";
const WEB_RESOURCE_DIR: &str = "web";
const PREFERRED_PORTS: [u16; 3] = [27653, 27654, 27655];

struct DesktopState {
    shutdown: ShutdownHandle,
    _proxy: RunningProxy,
    _runtime: tokio::runtime::Runtime,
}

fn main() -> Result<()> {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .setup(|app| {
            setup(app).map_err(|error| -> Box<dyn std::error::Error> {
                Box::<dyn std::error::Error>::from(error.to_string())
            })
        })
        .build(tauri::generate_context!())
        .context("failed to build desktop app")?;
    app.run(|app_handle, event| match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { .. },
            ..
        } if label == WINDOW_LABEL => {
            app_handle.state::<DesktopState>().shutdown.trigger();
            app_handle.exit(0);
        }
        RunEvent::ExitRequested { .. } => {
            app_handle.state::<DesktopState>().shutdown.trigger();
        }
        _ => {}
    });
    Ok(())
}

fn setup(app: &mut tauri::App) -> Result<()> {
    let data_dir = app
        .path()
        .app_data_dir()
        .context("failed to resolve app data directory")?;
    let log_dir = app
        .path()
        .app_log_dir()
        .context("failed to resolve app log directory")?;
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create log directory {}", log_dir.display()))?;
    let log_file_path = log_path(&log_dir);
    let log_file = File::create(&log_file_path)
        .with_context(|| format!("failed to create log file {}", log_file_path.display()))?;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(Mutex::new(log_file))
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize logging: {error}"))?;

    let web_dir = app
        .path()
        .resolve(WEB_RESOURCE_DIR, BaseDirectory::Resource)
        .context("failed to resolve web ui resource directory")?;
    let instances_path = instances_path(&data_dir);
    let active = {
        let list = InstanceList::load(&instances_path).context("failed to load instance list")?;
        list.active().cloned()
    };
    let runtime = tokio::runtime::Runtime::new().context("failed to start async runtime")?;
    let store = Arc::new(KeyringCredentialStore::default());
    let http = reqwest::Client::builder()
        .build()
        .context("failed to build http client")?;
    let proxy = runtime
        .block_on(DesktopProxy::start(ProxyConfig {
            web_dir,
            instances_path,
            instance: active,
            store,
            http,
            preferred_ports: PREFERRED_PORTS.to_vec(),
        }))
        .context("failed to start desktop proxy")?;
    let port = proxy.port();
    let launch_url = proxy.launch_url();
    let shutdown = proxy.shutdown_handle();
    app.manage(DesktopState {
        shutdown,
        _proxy: proxy,
        _runtime: runtime,
    });
    tracing::info!(port, "desktop proxy started");

    let app_handle = app.handle().clone();
    let launch = Url::parse(&launch_url).context("launch url is not valid")?;
    let window = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(launch))
        .title(WINDOW_TITLE)
        .inner_size(1280.0, 800.0)
        .min_inner_size(900.0, 600.0)
        .on_navigation(move |url| match navigation_action(port, url) {
            NavigationAction::Allow => true,
            NavigationAction::OpenExternal => {
                open_external(url);
                false
            }
            NavigationAction::Cancel => false,
        })
        .on_new_window(move |url, _features| {
            match navigation_action(port, &url) {
                NavigationAction::Allow => {
                    if let Some(window) = app_handle.get_webview_window(WINDOW_LABEL) {
                        let _ = window.navigate(url);
                    }
                }
                NavigationAction::OpenExternal => open_external(&url),
                NavigationAction::Cancel => {}
            }
            NewWindowResponse::Deny
        })
        .build()
        .context("failed to create main window")?;
    drop(window);
    tracing::info!("main window created");
    Ok(())
}

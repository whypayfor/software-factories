//! Serves a built web UI through the desktop proxy without the desktop shell.
//!
//! Prints the launch URL and runs until standard input closes. Tokens are only kept in memory.

use std::{path::PathBuf, sync::Arc};

use sf_desktop_core::{DesktopProxy, MemoryCredentialStore, ProxyConfig, ZoomLevel};
use tokio::io::AsyncReadExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let (Some(web_dir), Some(data_dir)) = (args.next(), args.next()) else {
        return Err("usage: serve <web-dir> <data-dir>".into());
    };
    let data_dir = PathBuf::from(data_dir);
    let proxy = DesktopProxy::start(ProxyConfig {
        web_dir: PathBuf::from(web_dir),
        instances_path: data_dir.join("instances.json"),
        zoom_path: data_dir.join("zoom.json"),
        instance: None,
        store: Arc::new(MemoryCredentialStore::new()),
        http: reqwest::Client::new(),
        preferred_ports: Vec::new(),
        on_zoom: Arc::new(|_level: ZoomLevel| {}),
    })
    .await?;
    println!("{}", proxy.launch_url());
    let mut ignored = Vec::new();
    tokio::io::stdin().read_to_end(&mut ignored).await?;
    proxy.shutdown().await;
    Ok(())
}

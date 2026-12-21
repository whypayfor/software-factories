//! Navigation rules for the desktop window.

use std::process::Command;

use tauri::Url;

/// The action to take for a navigation or new-window request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavigationAction {
    /// Load the URL in the desktop window.
    Allow,
    /// Cancel the request and open the URL in the system browser.
    OpenExternal,
    /// Cancel the request without opening anything.
    Cancel,
}

/// Decides how a URL should be handled given the proxy port.
pub(crate) fn navigation_action(port: u16, url: &Url) -> NavigationAction {
    if is_proxy_url(port, url) {
        NavigationAction::Allow
    } else if matches!(url.scheme(), "http" | "https") {
        NavigationAction::OpenExternal
    } else {
        NavigationAction::Cancel
    }
}

fn is_proxy_url(port: u16, url: &Url) -> bool {
    url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port() == Some(port)
        && url.username().is_empty()
        && url.password().is_none()
}

/// Opens an external web URL in the system browser.
pub(crate) fn open_external(url: &Url) {
    if !matches!(url.scheme(), "http" | "https") {
        return;
    }
    let host = url.host_str().unwrap_or("");
    tracing::info!(scheme = %url.scheme(), host, "opening external url");
    if let Err(error) = browser_command(url.as_str()).spawn() {
        tracing::warn!(error = %error, "failed to open external url");
    }
}

#[cfg(target_os = "windows")]
fn browser_command(url: &str) -> Command {
    let mut command = Command::new("rundll32");
    command.args(["url.dll,FileProtocolHandler", url]);
    command
}

#[cfg(target_os = "macos")]
fn browser_command(url: &str) -> Command {
    let mut command = Command::new("open");
    command.arg(url);
    command
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn browser_command(url: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

#[cfg(test)]
mod tests {
    use tauri::Url;

    use super::{NavigationAction, navigation_action};

    fn action(port: u16, raw: &str) -> NavigationAction {
        let url = Url::parse(raw).expect("url parses");
        navigation_action(port, &url)
    }

    #[test]
    fn allows_only_the_loopback_proxy_origin() {
        assert_eq!(
            action(45123, "http://127.0.0.1:45123/"),
            NavigationAction::Allow
        );
        assert_eq!(
            action(
                45123,
                "http://127.0.0.1:45123/desktop/enter?k=launch-secret"
            ),
            NavigationAction::Allow
        );
        assert_eq!(
            action(45123, "http://127.0.0.1:45123/v1/sessions"),
            NavigationAction::Allow
        );
    }

    #[test]
    fn opens_other_http_and_https_urls_externally() {
        assert_eq!(
            action(45123, "http://127.0.0.1:45124/"),
            NavigationAction::OpenExternal
        );
        assert_eq!(
            action(45123, "http://localhost:45123/"),
            NavigationAction::OpenExternal
        );
        assert_eq!(
            action(45123, "http://localhost.evil.test/"),
            NavigationAction::OpenExternal
        );
        assert_eq!(
            action(45123, "https://github.com/whypayfor/software-factories"),
            NavigationAction::OpenExternal
        );
        assert_eq!(
            action(45123, "https://127.0.0.1:45123/"),
            NavigationAction::OpenExternal
        );
        assert_eq!(
            action(45123, "http://user@127.0.0.1:45123/"),
            NavigationAction::OpenExternal
        );
    }

    #[test]
    fn cancels_non_web_schemes() {
        assert_eq!(
            action(45123, "file:///C:/Windows/System32/"),
            NavigationAction::Cancel
        );
        assert_eq!(
            action(45123, "javascript:alert(1)"),
            NavigationAction::Cancel
        );
        assert_eq!(
            action(45123, "tauri://localhost/"),
            NavigationAction::Cancel
        );
    }
}

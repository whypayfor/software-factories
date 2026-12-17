//! Host matching, secret rules and commit identity for the GitHub App.

use sf_db::GithubApp;
use sf_proto::node::{SecretInjection, SecretRule};

/// Name of the rule that attaches the installation token to git requests.
pub(crate) const GIT_RULE_NAME: &str = "github-git";
/// Name of the rule that attaches the installation token to API requests.
pub(crate) const API_RULE_NAME: &str = "github-api";
/// User name git over HTTPS expects for an installation token.
pub(crate) const GIT_USERNAME: &str = "x-access-token";

/// Hosts derived from the stored App's web and API URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GithubHosts {
    /// Host that serves git over HTTPS.
    pub(crate) git: String,
    /// Host that serves the REST API.
    pub(crate) api: String,
}

/// Derives the git and API hosts from an App's stored URLs.
pub(crate) fn app_hosts(app: &GithubApp) -> Option<GithubHosts> {
    let git = url_host(&app.web_url)?;
    let api = url_host(&app.api_url)?;
    Some(GithubHosts { git, api })
}

fn url_host(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn normalize_host(host: &str) -> String {
    let mut host = host.trim().to_ascii_lowercase();
    if let Some(stripped) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        host = stripped.to_owned();
    }
    if host.len() > 1 && host.ends_with('.') {
        host.pop();
    }
    host
}

/// Whether a secret host pattern matches `host`, as the node proxy matches it.
pub(crate) fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = normalize_host(pattern);
    let host = normalize_host(host);
    if let Some(suffix) = pattern.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        match host.strip_suffix(suffix) {
            Some(prefix) => prefix.len() > 1 && prefix.ends_with('.'),
            None => false,
        }
    } else {
        pattern == host
    }
}

/// Whether any secret host pattern overlaps either GitHub App host.
pub(crate) fn secret_overlaps_github(secret_hosts: &[String], hosts: &GithubHosts) -> bool {
    secret_hosts
        .iter()
        .any(|pattern| host_matches(pattern, &hosts.git) || host_matches(pattern, &hosts.api))
}

/// Builds the two rules that attach an installation token for a goal computer.
pub(crate) fn github_rules(hosts: &GithubHosts, token: &str) -> [SecretRule; 2] {
    [
        SecretRule {
            name: GIT_RULE_NAME.to_owned(),
            hosts: vec![hosts.git.clone()],
            inject: SecretInjection::BasicAuth {
                username: GIT_USERNAME.to_owned(),
            },
            value: token.to_owned(),
        },
        SecretRule {
            name: API_RULE_NAME.to_owned(),
            hosts: vec![hosts.api.clone()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: token.to_owned(),
        },
    ]
}

/// Builds `/etc/gitconfig` with the App bot identity and no credential helper.
pub(crate) fn gitconfig_content(app: &GithubApp) -> String {
    format!(
        "[user]\n\tname = {}[bot]\n\temail = {}+{}[bot]@users.noreply.github.com\n[credential]\n\thelper =\n",
        app.slug, app.bot_user_id, app.slug
    )
}

#[cfg(test)]
mod tests {
    use sf_core::ids::UserId;
    use time::OffsetDateTime;

    use super::*;

    fn app(web_url: &str, api_url: &str) -> GithubApp {
        GithubApp {
            app_id: 42,
            slug: "software-factory".to_owned(),
            client_id: "Iv1.test".to_owned(),
            bot_user_id: 777,
            web_url: web_url.to_owned(),
            api_url: api_url.to_owned(),
            webhooks_enabled: false,
            created_by: UserId::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn github_com_app_hosts_are_github_com_and_api_github_com() {
        let hosts =
            app_hosts(&app("https://github.com", "https://api.github.com")).expect("hosts parse");
        assert_eq!(hosts.git, "github.com");
        assert_eq!(hosts.api, "api.github.com");
    }

    #[test]
    fn secret_hosts_overlap_exact_and_wildcard_app_hosts() {
        let hosts = GithubHosts {
            git: "github.com".to_owned(),
            api: "api.github.com".to_owned(),
        };
        assert!(secret_overlaps_github(&["github.com".to_owned()], &hosts));
        assert!(secret_overlaps_github(
            &["api.github.com".to_owned()],
            &hosts
        ));
        assert!(secret_overlaps_github(&["*.github.com".to_owned()], &hosts));
        assert!(!secret_overlaps_github(&["example.com".to_owned()], &hosts));
        assert!(!secret_overlaps_github(
            &["*.example.com".to_owned()],
            &hosts
        ));
    }

    #[test]
    fn github_rules_use_git_basic_auth_and_api_bearer() {
        let hosts = GithubHosts {
            git: "github.com".to_owned(),
            api: "api.github.com".to_owned(),
        };
        let rules = github_rules(&hosts, "ghs-token");
        assert_eq!(
            rules[0],
            SecretRule {
                name: "github-git".to_owned(),
                hosts: vec!["github.com".to_owned()],
                inject: SecretInjection::BasicAuth {
                    username: "x-access-token".to_owned(),
                },
                value: "ghs-token".to_owned(),
            }
        );
        assert_eq!(
            rules[1],
            SecretRule {
                name: "github-api".to_owned(),
                hosts: vec!["api.github.com".to_owned()],
                inject: SecretInjection::Header {
                    header: "authorization".to_owned(),
                    prefix: "Bearer ".to_owned(),
                },
                value: "ghs-token".to_owned(),
            }
        );
    }

    #[test]
    fn gitconfig_has_bot_name_email_and_empty_credential_helper() {
        let content = gitconfig_content(&app("https://github.com", "https://api.github.com"));
        assert_eq!(
            content,
            "[user]\n\tname = software-factory[bot]\n\temail = 777+software-factory[bot]@users.noreply.github.com\n[credential]\n\thelper =\n"
        );
    }
}

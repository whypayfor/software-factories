//! Secret resolution delivery to nodes and secret-use recording.

use std::sync::Arc;

use futures::future::BoxFuture;
use sf_core::{
    authz::Principal,
    compute::ComputerState,
    ids::{ComputerId, NodeId, OrgId},
    store::StoreResult,
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, AuditLog, Computers, GithubStore, SecretOwner, Secrets,
    Sessions,
};
use sf_proto::node::{ControlMessage, SecretRule, SecretUse};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    github::{
        rules::{
            API_RULE_NAME, GIT_RULE_NAME, GithubHosts, app_hosts, github_rules,
            secret_overlaps_github,
        },
        tokens::{CachedInstallationToken, GithubTokens, RefreshTokenOutcome},
    },
    nodes::NodeHub,
};

const GITHUB_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Delivers resolved secrets to nodes and records secret use reports.
#[derive(Clone)]
pub struct SecretDeliverer {
    secrets: Arc<Secrets>,
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    hub: NodeHub,
    audit: AuditLog,
    github: GithubStore,
    github_tokens: Arc<GithubTokens>,
}

impl SecretDeliverer {
    /// Creates a deliverer from its storage, hub and audit handles.
    pub fn new(
        secrets: Arc<Secrets>,
        computers: Arc<Computers>,
        sessions: Arc<Sessions>,
        hub: NodeHub,
        audit: AuditLog,
    ) -> Self {
        let db = sessions.audit_log().db();
        let github = GithubStore::from_secrets(db, secrets.as_ref().clone());
        let github_tokens = Arc::new(GithubTokens::new(github.clone(), audit.clone()));
        Self {
            secrets,
            computers,
            sessions,
            hub,
            audit,
            github,
            github_tokens,
        }
    }

    /// Returns the installation token cache used by this deliverer.
    #[cfg(test)]
    pub(crate) fn github_tokens(&self) -> &Arc<GithubTokens> {
        &self.github_tokens
    }

    fn deliver_computer_future(&self, computer_id: ComputerId) -> BoxFuture<'_, StoreResult<bool>> {
        Box::pin(async move { self.deliver_computer_inner(computer_id).await })
    }

    /// Sends the full resolved secret list for one computer to its node.
    pub async fn deliver_computer(&self, computer_id: ComputerId) -> StoreResult<bool> {
        self.deliver_computer_inner(computer_id).await
    }

    async fn deliver_computer_inner(&self, computer_id: ComputerId) -> StoreResult<bool> {
        let Some(computer) = self.computers.get(computer_id).await? else {
            return Ok(false);
        };
        if matches!(
            computer.state,
            ComputerState::Destroyed | ComputerState::Failed { .. } | ComputerState::Suspended
        ) {
            return Ok(false);
        }
        let Some(node_id) = computer.node_id else {
            return Ok(false);
        };
        let materials = self
            .secrets
            .resolve_for_principal(computer.org_id, computer.created_by)
            .await?;
        let mut github_context: Option<GithubHosts> = None;
        let mut github_rules_list: Vec<SecretRule> = Vec::new();
        let mut replaced_outdated = false;
        if computer.goal_id.is_some()
            && let Some(installation) = self.github.installation_for_org(computer.org_id).await?
        {
            if installation.suspended_at.is_some() {
                self.github_tokens.invalidate(installation.installation_id);
            } else if let Some(app) = self.github.app().await? {
                if let Some(hosts) = app_hosts(&app) {
                    let delivery = self
                        .github_tokens
                        .token_for_delivery(installation.installation_id)
                        .await;
                    replaced_outdated = delivery.replaced_outdated;
                    if let Some(token) = delivery.token {
                        github_rules_list.extend(github_rules(&hosts, token.token()));
                    }
                    github_context = Some(hosts);
                } else {
                    warn!(
                        app_id = app.app_id,
                        "github app has an invalid web or api url; skipping token delivery"
                    );
                }
            }
        }
        let mut names = Vec::new();
        let mut dropped_names = Vec::new();
        let mut rules = Vec::with_capacity(materials.len() + github_rules_list.len());
        for material in materials {
            if github_context
                .as_ref()
                .is_some_and(|hosts| secret_overlaps_github(&material.hosts, hosts))
            {
                dropped_names.push(material.name);
                continue;
            }
            names.push(material.name.clone());
            rules.push(SecretRule {
                name: material.name,
                hosts: material.hosts,
                inject: material.injection,
                value: material.value,
            });
        }
        if !github_rules_list.is_empty() {
            names.push(GIT_RULE_NAME.to_owned());
            names.push(API_RULE_NAME.to_owned());
            rules.extend(github_rules_list);
        }
        let message = ControlMessage::SetComputerSecrets { computer_id, rules };
        if !self.hub.send_message(node_id, message).await {
            debug!(
                node_id = %node_id,
                computer_id = %computer_id,
                "node is not connected; secrets will be sent on reconnect"
            );
            return Ok(false);
        }
        if !names.is_empty() || !dropped_names.is_empty() {
            let context = AuditContext {
                computer_id: Some(computer_id),
                ..AuditContext::default()
            };
            let mut detail = serde_json::json!({
                "computer_id": computer_id.to_string(),
                "secrets": names,
                "node_id": node_id.to_string(),
            });
            if !dropped_names.is_empty() {
                detail["dropped"] = serde_json::json!(dropped_names);
            }
            crate::audit::record_now(
                &self.audit,
                Some(computer.org_id),
                AuditActor::System,
                AuditAction::SecretDelivered,
                &computer_id.to_string(),
                detail,
                &context,
            )
            .await?;
        }
        if replaced_outdated
            && let Err(error) = self
                .deliver_other_goal_computers(computer.org_id, computer_id)
                .await
        {
            warn!(
                org_id = %computer.org_id,
                error = %error,
                "failed to deliver refreshed github token to running goal computers"
            );
        }
        Ok(true)
    }

    async fn deliver_other_goal_computers(
        &self,
        org: OrgId,
        except: ComputerId,
    ) -> StoreResult<()> {
        let computers = self.computers.list_running_for_org(org).await?;
        for computer in computers {
            if computer.id == except || computer.goal_id.is_none() {
                continue;
            }
            if let Err(error) = self.deliver_computer_future(computer.id).await {
                warn!(
                    computer_id = %computer.id,
                    error = %error,
                    "failed to deliver refreshed secrets to goal computer"
                );
            }
        }
        Ok(())
    }

    async fn deliver_goal_computers(&self, org: OrgId) {
        match self.computers.list_running_for_org(org).await {
            Ok(computers) => {
                for computer in computers {
                    if computer.goal_id.is_none() {
                        continue;
                    }
                    if let Err(error) = self.deliver_computer(computer.id).await {
                        warn!(
                            computer_id = %computer.id,
                            error = %error,
                            "failed to deliver goal computer secrets"
                        );
                    }
                }
            }
            Err(error) => warn!(
                org_id = %org,
                error = %error,
                "failed to list running computers for secret delivery"
            ),
        }
    }

    /// Refreshes installation tokens near expiry and resends rules to running goal computers.
    pub async fn refresh_github_tokens_once(&self) -> StoreResult<()> {
        let installations = self.github.list_installations().await?;
        for installation in installations {
            let has_goal_computer = self
                .computers
                .list_running_for_org(installation.org_id)
                .await?
                .iter()
                .any(|computer| computer.goal_id.is_some());
            if !has_goal_computer {
                continue;
            }
            if installation.suspended_at.is_some() {
                if self.github_tokens.invalidate(installation.installation_id) {
                    self.deliver_goal_computers(installation.org_id).await;
                }
                continue;
            }
            if !self.github_tokens.is_tracked(installation.installation_id) {
                continue;
            }
            match self
                .github_tokens
                .refresh_token(installation.installation_id)
                .await
            {
                RefreshTokenOutcome::Refreshed => {
                    self.deliver_goal_computers(installation.org_id).await;
                }
                RefreshTokenOutcome::Missing => {
                    if self.github_tokens.invalidate(installation.installation_id) {
                        self.deliver_goal_computers(installation.org_id).await;
                    }
                }
                RefreshTokenOutcome::NotDue
                | RefreshTokenOutcome::Failed
                | RefreshTokenOutcome::Backoff => {}
            }
        }
        Ok(())
    }

    /// Runs the installation token refresh loop until `shutdown` is cancelled.
    pub async fn run_github_token_refresh(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = self.refresh_github_tokens_once().await {
                warn!(error = %error, "failed to refresh github installation tokens");
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(GITHUB_REFRESH_INTERVAL) => {}
            }
        }
    }

    /// Returns a token for listing repositories, resending rules when it replaces an old token.
    pub(crate) async fn github_token_for_repositories(
        &self,
        org: OrgId,
        installation_id: i64,
    ) -> Option<CachedInstallationToken> {
        let delivery = self.github_tokens.token_for_delivery(installation_id).await;
        if delivery.replaced_outdated {
            self.deliver_goal_computers(org).await;
        }
        delivery.token
    }

    /// Removes GitHub App rules from running goal computers after an installation is unlinked.
    pub async fn github_installation_removed(&self, org: OrgId, installation_id: i64) {
        self.github_tokens.invalidate(installation_id);
        self.deliver_goal_computers(org).await;
    }

    /// Resends secrets to every running computer in `org` that a secret change affects.
    pub async fn deliver_secret_change(&self, org: OrgId, owner: SecretOwner) -> StoreResult<()> {
        let computers = self.computers.list_running_for_org(org).await?;
        for computer in computers {
            let applies = match owner {
                SecretOwner::Org(id) => id == org,
                SecretOwner::User(id) => computer.created_by == Principal::User(id),
                SecretOwner::ServiceAccount(id) => {
                    computer.created_by == Principal::ServiceAccount(id)
                }
            };
            if !applies {
                continue;
            }
            if let Err(error) = self.deliver_computer(computer.id).await {
                warn!(
                    computer_id = %computer.id,
                    error = %error,
                    "failed to deliver secrets after a secret change"
                );
            }
        }
        Ok(())
    }

    /// Resends secrets to every running computer hosted on `node`.
    pub async fn deliver_node(&self, node: NodeId) -> StoreResult<()> {
        let computers = self.computers.list_running_on_node(node).await?;
        for computer in computers {
            if let Err(error) = self.deliver_computer(computer.id).await {
                warn!(
                    node_id = %node,
                    computer_id = %computer.id,
                    error = %error,
                    "failed to deliver secrets to reconnected node"
                );
            }
        }
        Ok(())
    }

    /// Records secret uses reported by the node hosting the computer.
    pub async fn record_uses(
        &self,
        node: NodeId,
        computer_id: ComputerId,
        uses: Vec<SecretUse>,
    ) -> StoreResult<()> {
        let Some(computer) = self.computers.get(computer_id).await? else {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring secret use report for unknown computer"
            );
            return Ok(());
        };
        if computer.node_id != Some(node) {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring secret use report from a node not hosting the computer"
            );
            return Ok(());
        }
        let materials = self
            .secrets
            .resolve_for_principal(computer.org_id, computer.created_by)
            .await?;
        let session_id = self
            .sessions
            .list_active_on_computer(computer_id)
            .await?
            .last()
            .map(|session| session.id);
        let context = AuditContext {
            computer_id: Some(computer_id),
            session_id,
            ..AuditContext::default()
        };
        for secret_use in uses {
            let Some(secret) = materials
                .iter()
                .find(|material| material.name == secret_use.name)
            else {
                debug!(
                    computer_id = %computer_id,
                    name = %secret_use.name,
                    "ignoring secret use for an unknown secret"
                );
                continue;
            };
            let recorded = self
                .secrets
                .record_use_audited(
                    computer.org_id,
                    secret.id,
                    computer_id,
                    session_id,
                    &secret_use.name,
                    &secret_use.host,
                    secret_use.count,
                    AuditActor::System,
                    &context,
                )
                .await?;
            if !recorded {
                debug!(
                    computer_id = %computer_id,
                    secret_id = %secret.id,
                    "secret disappeared before its use was recorded"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use serde_json::{Value, json};
    use sf_core::{
        authz::Principal,
        compute::ComputerState,
        ids::{ComputerId, GoalId, NodeId, PoolId},
    };
    use sf_db::{
        AuditActor, AuditContext, Computers, GithubAccountKind, GoalStore, GoalVisibility,
        NewComputer, NewGithubApp, NewGithubInstallation, NewGoal, Placement, SecretOwner,
        insert_test_node, insert_test_pool,
    };
    use sf_proto::node::{ControlMessage, SecretInjection, SecretRule};
    use time::{OffsetDateTime, macros::datetime};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::{
        control::test_support::test_spec,
        github::{
            TEST_PRIVATE_KEY_PEM,
            fake::{FakeInstallation, FakeServer, LogCapture},
        },
        http::test_support::{RouteEnv, request, test_env},
        nodes::hub::LinkOutgoing,
    };

    const INSTALLATION_ID: i64 = 7001;
    const OLD_TOKEN: &str = "ghs-old-token-marker";
    const NEW_TOKEN: &str = "ghs-new-token-marker";
    const OLD_EXPIRY: &str = "2026-12-17T01:00:00Z";
    const NEW_EXPIRY: &str = "2026-12-17T02:15:00Z";
    const START: OffsetDateTime = datetime!(2026-12-17 00:00:00 UTC);

    struct RunningFixture {
        goal: GoalId,
        goal_computer: ComputerId,
        other_goal_computer: ComputerId,
        non_goal_computer: ComputerId,
        rx: mpsc::Receiver<LinkOutgoing>,
        _cancel: CancellationToken,
    }

    async fn create_goal(env: &RouteEnv) -> GoalId {
        GoalStore::new(env.db.clone())
            .create_audited(
                env.org,
                AuditActor::System,
                env.owner_user,
                NewGoal {
                    project_id: env.project,
                    name: "GitHub goal".to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    default_placement: Placement::Fresh,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                    orchestrator_model: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates goal")
            .id
    }

    async fn create_running_computer(
        env: &RouteEnv,
        pool: PoolId,
        node: NodeId,
        goal: Option<GoalId>,
    ) -> ComputerId {
        let computers = Computers::new(env.db.clone());
        let computer = computers
            .create(NewComputer {
                org_id: env.org,
                project_id: env.project,
                pool_id: pool,
                name: Some("test".to_owned()),
                spec: test_spec(),
                created_by: Principal::User(env.owner_user),
                requested_by: None,
            })
            .await
            .expect("creates computer");
        assert!(
            computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        if let Some(goal) = goal {
            sqlx::query("UPDATE computers SET goal_id = $2 WHERE id = $1")
                .bind(computer.id.as_uuid())
                .bind(goal.as_uuid())
                .execute(env.db.pool())
                .await
                .expect("assigns goal");
        }
        computer.id
    }

    async fn fixture(env: &RouteEnv) -> RunningFixture {
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let (_, rx, cancel) = env.state.hub.connect(node);
        let goal = create_goal(env).await;
        let goal_computer = create_running_computer(env, pool, node, Some(goal)).await;
        let other_goal_computer = create_running_computer(env, pool, node, Some(goal)).await;
        let non_goal_computer = create_running_computer(env, pool, node, None).await;
        RunningFixture {
            goal,
            goal_computer,
            other_goal_computer,
            non_goal_computer,
            rx,
            _cancel: cancel,
        }
    }

    async fn install_app(env: &RouteEnv, fake: &FakeServer) {
        fake.fake.add_installation(FakeInstallation::org(
            INSTALLATION_ID,
            501,
            "acme-github",
            None,
        ));
        env.state
            .github_store()
            .create_app_audited(
                NewGithubApp {
                    app_id: 4242,
                    slug: "software-factory".to_owned(),
                    client_id: "Iv1.fake-client".to_owned(),
                    bot_user_id: 777,
                    web_url: "https://github.com".to_owned(),
                    api_url: format!("{}/api/v3", fake.base_url),
                    private_key: TEST_PRIVATE_KEY_PEM.to_owned(),
                    client_secret: "client-secret".to_owned(),
                    webhook_secret: "webhook-secret".to_owned(),
                    webhooks_enabled: false,
                    created_by: env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("creates app");
        env.state
            .github_store()
            .link_installation_audited(
                NewGithubInstallation {
                    installation_id: INSTALLATION_ID,
                    org_id: env.org,
                    account_id: 501,
                    account_login: "acme-github".to_owned(),
                    account_kind: GithubAccountKind::Organization,
                    suspended_at: None,
                    linked_by: env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("links installation");
    }

    fn token_responses(responses: &[(&str, &str)]) -> Vec<(String, String)> {
        responses
            .iter()
            .map(|(token, expires)| ((*token).to_owned(), (*expires).to_owned()))
            .collect()
    }

    fn rules_by_name(rules: &[SecretRule]) -> BTreeMap<String, SecretRule> {
        rules
            .iter()
            .map(|rule| (rule.name.clone(), rule.clone()))
            .collect()
    }

    async fn recv_secrets(rx: &mut mpsc::Receiver<LinkOutgoing>) -> (ComputerId, Vec<SecretRule>) {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("secrets delivery timeout")
            .expect("channel open")
        {
            LinkOutgoing::Message(ControlMessage::SetComputerSecrets { computer_id, rules }) => {
                (computer_id, rules)
            }
            _ => panic!("expected SetComputerSecrets"),
        }
    }

    fn assert_no_message(rx: &mut mpsc::Receiver<LinkOutgoing>) {
        assert!(
            matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "unexpected control message"
        );
    }

    #[tokio::test]
    async fn goal_delivery_adds_github_rules_and_drops_user_secret_bound_to_github() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake
            .set_token_responses(token_responses(&[(OLD_TOKEN, OLD_EXPIRY)]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        env.state
            .secrets
            .create_audited(
                env.org,
                SecretOwner::User(env.owner_user),
                "GITHUB_PAT",
                vec!["github.com".to_owned()],
                SecretInjection::Header {
                    header: "authorization".to_owned(),
                    prefix: "token ".to_owned(),
                },
                "ghp-secret-value",
                AuditActor::User(env.owner_user),
                &AuditContext::default(),
            )
            .await
            .expect("creates user secret");
        let deliverer = Arc::clone(&env.state.secret_delivery);
        assert!(
            deliverer
                .deliver_computer(fixture.goal_computer)
                .await
                .expect("delivers goal computer")
        );
        let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
        assert_eq!(computer_id, fixture.goal_computer);
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 2);
        assert!(!map.contains_key("GITHUB_PAT"));
        let git = &map["github-git"];
        assert_eq!(git.hosts, vec!["github.com".to_owned()]);
        assert_eq!(
            git.inject,
            SecretInjection::BasicAuth {
                username: "x-access-token".to_owned(),
            }
        );
        assert_eq!(git.value, OLD_TOKEN);
        let api = &map["github-api"];
        assert_eq!(api.hosts, vec!["127.0.0.1".to_owned()]);
        assert_eq!(
            api.inject,
            SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            }
        );
        assert_eq!(api.value, OLD_TOKEN);
        let requests = fake.fake.access_token_requests();
        assert_eq!(
            requests,
            vec![json!({
                "permissions": {
                    "contents": "write",
                    "metadata": "read",
                    "pull_requests": "read",
                    "checks": "read",
                    "statuses": "read",
                }
            })]
        );
        let issued: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'github.token_issued' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads token audit");
        assert_eq!(issued["installation_id"], INSTALLATION_ID);
        assert_eq!(
            issued["permissions"],
            json!({
                "contents": "write",
                "metadata": "read",
                "pull_requests": "read",
                "checks": "read",
                "statuses": "read",
            })
        );
        assert_eq!(issued["expires_at"], OLD_EXPIRY);
        assert!(!issued.to_string().contains(OLD_TOKEN));
        let delivery: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'secret.delivered' AND target = $1
             ORDER BY id DESC LIMIT 1",
        )
        .bind(fixture.goal_computer.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads delivery audit");
        assert_eq!(delivery["secrets"], json!(["github-git", "github-api"]));
        assert_eq!(delivery["dropped"], json!(["GITHUB_PAT"]));
        let delivery_text = delivery.to_string();
        assert!(!delivery_text.contains("ghp-secret-value"));
        assert!(!delivery_text.contains(OLD_TOKEN));

        assert!(
            deliverer
                .deliver_computer(fixture.non_goal_computer)
                .await
                .expect("delivers non-goal computer")
        );
        let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
        assert_eq!(computer_id, fixture.non_goal_computer);
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 1);
        assert_eq!(map["GITHUB_PAT"].value, "ghp-secret-value");
        assert!(!map.contains_key("github-git"));
        assert!(!map.contains_key("github-api"));
        assert_eq!(fake.fake.token_issue_count(), 1);
        let non_goal_delivery: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'secret.delivered' AND target = $1
             ORDER BY id DESC LIMIT 1",
        )
        .bind(fixture.non_goal_computer.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads non-goal delivery audit");
        assert!(non_goal_delivery.get("dropped").is_none());
        assert_eq!(non_goal_delivery["secrets"], json!(["GITHUB_PAT"]));
        let _ = fixture.goal;
    }

    #[tokio::test]
    async fn twenty_concurrent_goal_deliveries_mint_one_token() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake
            .set_token_responses(token_responses(&[(OLD_TOKEN, OLD_EXPIRY)]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        fake.fake.block_next_token();
        let mut tasks = Vec::new();
        for _ in 0..20 {
            let deliverer = Arc::clone(&env.state.secret_delivery);
            let computer_id = fixture.goal_computer;
            tasks.push(tokio::spawn(async move {
                deliverer.deliver_computer(computer_id).await
            }));
        }
        fake.fake.wait_token_started().await;
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        assert_eq!(fake.fake.token_issue_count(), 1);
        fake.fake.release_token();
        for task in tasks {
            assert!(
                task.await
                    .expect("delivery task")
                    .expect("delivers computer")
            );
        }
        assert_eq!(fake.fake.token_issue_count(), 1);
        let issued_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'github.token_issued'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts token audits");
        assert_eq!(issued_count, 1);
        for _ in 0..20 {
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_eq!(computer_id, fixture.goal_computer);
            assert!(rules_by_name(&rules)["github-git"].value == OLD_TOKEN);
        }
    }

    #[tokio::test]
    async fn refresh_replaces_token_under_15_minutes_and_resends_to_running_goal_computers_only() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake.set_token_responses(token_responses(&[
            (OLD_TOKEN, OLD_EXPIRY),
            (NEW_TOKEN, NEW_EXPIRY),
        ]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        let deliverer = Arc::clone(&env.state.secret_delivery);
        for computer in [
            fixture.goal_computer,
            fixture.other_goal_computer,
            fixture.non_goal_computer,
        ] {
            deliverer
                .deliver_computer(computer)
                .await
                .expect("delivers computer");
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_eq!(computer_id, computer);
            if computer != fixture.non_goal_computer {
                assert_eq!(rules_by_name(&rules)["github-git"].value, OLD_TOKEN);
            }
        }
        assert_eq!(fake.fake.token_issue_count(), 1);
        deliverer
            .github_tokens()
            .set_time(datetime!(2026-12-17 00:50:00 UTC));
        deliverer
            .refresh_github_tokens_once()
            .await
            .expect("refreshes tokens");
        assert_eq!(fake.fake.token_issue_count(), 2);
        let mut refreshed = BTreeMap::new();
        for _ in 0..2 {
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_ne!(computer_id, fixture.non_goal_computer);
            refreshed.insert(computer_id, rules);
        }
        assert!(refreshed.contains_key(&fixture.goal_computer));
        assert!(refreshed.contains_key(&fixture.other_goal_computer));
        for rules in refreshed.values() {
            let map = rules_by_name(rules);
            assert_eq!(map["github-git"].value, NEW_TOKEN);
            assert_eq!(map["github-api"].value, NEW_TOKEN);
        }
        assert_no_message(&mut fixture.rx);
        assert_eq!(
            deliverer
                .github_tokens()
                .cached(INSTALLATION_ID)
                .expect("cached token")
                .expires_at(),
            datetime!(2026-12-17 02:15:00 UTC)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_mint_keeps_old_rules_and_retries_with_backoff_without_logging_token() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake.set_token_responses(token_responses(&[
            (OLD_TOKEN, OLD_EXPIRY),
            (NEW_TOKEN, NEW_EXPIRY),
        ]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        let deliverer = Arc::clone(&env.state.secret_delivery);
        deliverer
            .deliver_computer(fixture.goal_computer)
            .await
            .expect("delivers goal computer");
        let (_, rules) = recv_secrets(&mut fixture.rx).await;
        assert_eq!(rules_by_name(&rules)["github-git"].value, OLD_TOKEN);
        deliverer
            .github_tokens()
            .set_time(datetime!(2026-12-17 00:50:00 UTC));
        fake.fake.fail_next_token_requests(500, 1);
        let capture = LogCapture::new();
        {
            let _guard = capture.install();
            deliverer
                .refresh_github_tokens_once()
                .await
                .expect("refresh completes");
        }
        assert_eq!(fake.fake.token_issue_count(), 2);
        assert_no_message(&mut fixture.rx);
        let cached = deliverer
            .github_tokens()
            .cached(INSTALLATION_ID)
            .expect("old token kept");
        assert_eq!(cached.expires_at(), datetime!(2026-12-17 01:00:00 UTC));
        let logs = capture.contents();
        assert!(logs.contains("failed to mint github installation token"));
        assert!(!logs.contains(OLD_TOKEN));
        assert!(!logs.contains(NEW_TOKEN));
        deliverer
            .github_tokens()
            .set_time(datetime!(2026-12-17 00:50:15 UTC));
        deliverer
            .refresh_github_tokens_once()
            .await
            .expect("backoff refresh completes");
        assert_eq!(fake.fake.token_issue_count(), 2);
        assert_no_message(&mut fixture.rx);
        deliverer
            .github_tokens()
            .set_time(datetime!(2026-12-17 00:51:00 UTC));
        deliverer
            .refresh_github_tokens_once()
            .await
            .expect("retry refresh completes");
        assert_eq!(fake.fake.token_issue_count(), 3);
        let mut retried = BTreeMap::new();
        for _ in 0..2 {
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_ne!(computer_id, fixture.non_goal_computer);
            retried.insert(computer_id, rules);
        }
        assert!(retried.contains_key(&fixture.goal_computer));
        assert!(retried.contains_key(&fixture.other_goal_computer));
        for rules in retried.values() {
            assert_eq!(rules_by_name(rules)["github-git"].value, NEW_TOKEN);
        }
        assert_no_message(&mut fixture.rx);
    }

    #[tokio::test]
    async fn unlink_removes_rules_from_running_goal_computers() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake
            .set_token_responses(token_responses(&[(OLD_TOKEN, OLD_EXPIRY)]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        env.state
            .secret_delivery
            .deliver_computer(fixture.goal_computer)
            .await
            .expect("delivers goal computer");
        let (_, rules) = recv_secrets(&mut fixture.rx).await;
        assert!(rules_by_name(&rules).contains_key("github-git"));
        let response = request(
            &env.state,
            "DELETE",
            "/v1/github/installation",
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
        let mut updated = BTreeMap::new();
        for _ in 0..2 {
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_ne!(computer_id, fixture.non_goal_computer);
            updated.insert(computer_id, rules);
        }
        assert!(updated.contains_key(&fixture.goal_computer));
        assert!(updated.contains_key(&fixture.other_goal_computer));
        for rules in updated.values() {
            let map = rules_by_name(rules);
            assert!(!map.contains_key("github-git"));
            assert!(!map.contains_key("github-api"));
        }
        assert_no_message(&mut fixture.rx);
        assert!(
            env.state
                .secret_delivery
                .github_tokens()
                .cached(INSTALLATION_ID)
                .is_none()
        );
    }

    #[tokio::test]
    async fn suspension_removes_rules_from_running_goal_computers() {
        let Some(env) = test_env().await else {
            return;
        };
        let fake = FakeServer::start().await;
        fake.fake
            .set_token_responses(token_responses(&[(OLD_TOKEN, OLD_EXPIRY)]));
        env.state.secret_delivery.github_tokens().set_time(START);
        install_app(&env, &fake).await;
        let mut fixture = fixture(&env).await;
        env.state
            .secret_delivery
            .deliver_computer(fixture.goal_computer)
            .await
            .expect("delivers goal computer");
        let (_, rules) = recv_secrets(&mut fixture.rx).await;
        assert!(rules_by_name(&rules).contains_key("github-git"));
        sqlx::query("UPDATE github_installations SET suspended_at = now()")
            .execute(env.db.pool())
            .await
            .expect("suspends installation");
        env.state
            .secret_delivery
            .refresh_github_tokens_once()
            .await
            .expect("refreshes tokens");
        let mut updated = BTreeMap::new();
        for _ in 0..2 {
            let (computer_id, rules) = recv_secrets(&mut fixture.rx).await;
            assert_ne!(computer_id, fixture.non_goal_computer);
            updated.insert(computer_id, rules);
        }
        assert!(updated.contains_key(&fixture.goal_computer));
        assert!(updated.contains_key(&fixture.other_goal_computer));
        for rules in updated.values() {
            let map = rules_by_name(rules);
            assert!(!map.contains_key("github-git"));
            assert!(!map.contains_key("github-api"));
        }
        assert_no_message(&mut fixture.rx);
        assert!(
            env.state
                .secret_delivery
                .github_tokens()
                .cached(INSTALLATION_ID)
                .is_none()
        );
    }

    #[tokio::test]
    async fn periodic_secret_delivery_skips_suspended_computers() {
        let Some(env) = test_env().await else {
            return;
        };
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let (_, mut rx, _cancel) = env.state.hub.connect(node);
        let computers = Computers::new(env.db.clone());
        let computer = computers
            .create(NewComputer {
                org_id: env.org,
                project_id: env.project,
                pool_id: pool,
                name: Some("sleeping".to_owned()),
                spec: test_spec(),
                created_by: Principal::User(env.owner_user),
                requested_by: None,
            })
            .await
            .expect("creates computer");
        assert!(
            computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        assert!(
            computers
                .set_state(computer.id, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        env.state
            .secrets
            .create_audited(
                env.org,
                SecretOwner::Org(env.org),
                "API_TOKEN",
                vec!["api.example.com".to_owned()],
                SecretInjection::Header {
                    header: "authorization".to_owned(),
                    prefix: "Bearer ".to_owned(),
                },
                "suspended-secret-value",
                AuditActor::User(env.owner_user),
                &AuditContext::default(),
            )
            .await
            .expect("creates secret");
        let deliverer = Arc::clone(&env.state.secret_delivery);
        assert!(
            !deliverer
                .deliver_computer(computer.id)
                .await
                .expect("delivery skips suspended computer")
        );
        deliverer
            .deliver_secret_change(env.org, SecretOwner::Org(env.org))
            .await
            .expect("secret change delivery completes");
        deliverer
            .deliver_node(node)
            .await
            .expect("node delivery completes");
        assert_no_message(&mut rx);
    }
}

//! Secret resolution delivery to nodes and secret-use recording.

use std::sync::Arc;

use sf_core::{
    authz::Principal,
    compute::ComputerState,
    ids::{ComputerId, NodeId, OrgId},
    store::StoreResult,
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, AuditLog, Computers, SecretOwner, Secrets, Sessions,
};
use sf_proto::node::{ControlMessage, SecretRule, SecretUse};
use tracing::{debug, warn};

use crate::nodes::NodeHub;

/// Delivers resolved secrets to nodes and records secret use reports.
#[derive(Clone)]
pub struct SecretDeliverer {
    secrets: Arc<Secrets>,
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    hub: NodeHub,
    audit: AuditLog,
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
        Self {
            secrets,
            computers,
            sessions,
            hub,
            audit,
        }
    }

    /// Sends the full resolved secret list for one computer to its node.
    pub async fn deliver_computer(&self, computer_id: ComputerId) -> StoreResult<bool> {
        let Some(computer) = self.computers.get(computer_id).await? else {
            return Ok(false);
        };
        if matches!(
            computer.state,
            ComputerState::Destroyed | ComputerState::Failed { .. }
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
        let names: Vec<String> = materials
            .iter()
            .map(|material| material.name.clone())
            .collect();
        let rules: Vec<SecretRule> = materials
            .into_iter()
            .map(|material| SecretRule {
                name: material.name,
                hosts: material.hosts,
                inject: material.injection,
                value: material.value,
            })
            .collect();
        let message = ControlMessage::SetComputerSecrets { computer_id, rules };
        if !self.hub.send_message(node_id, message).await {
            debug!(
                node_id = %node_id,
                computer_id = %computer_id,
                "node is not connected; secrets will be sent on reconnect"
            );
            return Ok(false);
        }
        if !names.is_empty() {
            let context = AuditContext {
                computer_id: Some(computer_id),
                ..AuditContext::default()
            };
            crate::audit::record_now(
                &self.audit,
                Some(computer.org_id),
                AuditActor::System,
                AuditAction::SecretDelivered,
                &computer_id.to_string(),
                serde_json::json!({
                    "computer_id": computer_id.to_string(),
                    "secrets": names,
                    "node_id": node_id.to_string(),
                }),
                &context,
            )
            .await?;
        }
        Ok(true)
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

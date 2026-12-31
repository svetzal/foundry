//! What the owner lets this daemon's executive do without being asked.
use super::FoundryService;
use serde::Deserialize;
use tonic::Status;

/// `executive-policy.json`, beside the ledger. Every field is optional.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ExecutivePolicy {
    /// Provider for new investigations. Existing cases keep their provider.
    pub assessment_provider: foundry_sdk::gateway::AgentProvider,
    /// Repair work and decide escalations under standing authority.
    pub self_heal: bool,
    pub self_heal_excluded_projects: Vec<String>,
    /// Most executive repairs waiting or running at once.
    pub max_active_repairs: usize,
    /// Projects whose campaigns the executive may recheck from settled evidence.
    pub campaign_settlement_recheck_projects: Vec<String>,
    /// Stands for a file that cannot be understood. It permits nothing.
    #[serde(skip)]
    pub unreadable: bool,
}

impl Default for ExecutivePolicy {
    fn default() -> Self {
        Self {
            assessment_provider: foundry_sdk::gateway::AgentProvider::Codex,
            self_heal: true,
            self_heal_excluded_projects: Vec::new(),
            max_active_repairs: 2,
            campaign_settlement_recheck_projects: Vec::new(),
            unreadable: false,
        }
    }
}

impl ExecutivePolicy {
    pub fn unreadable() -> Self {
        Self {
            unreadable: true,
            ..Self::default()
        }
    }

    pub fn heals(&self, project: &str) -> bool {
        self.forbids(project).is_none()
    }

    /// Why the executive may not act on `project`, if it may not.
    pub fn forbids(&self, project: &str) -> Option<String> {
        if self.unreadable {
            Some("Foundry cannot read executive-policy.json, so it may not act".into())
        } else if !self.self_heal {
            Some("self_heal is off in executive-policy.json".into())
        } else if self.self_heal_excluded_projects.iter().any(|name| name == project) {
            Some(format!("executive-policy.json excludes {project}"))
        } else {
            None
        }
    }
}

impl FoundryService {
    /// The policy in force. A missing file is the default policy; one that
    /// cannot be read or understood is an error, never a permission.
    pub(super) async fn executive_policy(&self) -> Result<ExecutivePolicy, Status> {
        let path = self.work_items_path.with_file_name("executive-policy.json");
        match foundry_sdk::files::nonblocking::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                Status::unavailable(format!("Cannot read executive-policy.json: {error}"))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ExecutivePolicy::default())
            }
            Err(error) => {
                Err(Status::unavailable(format!("Cannot read executive-policy.json: {error}")))
            }
        }
    }
}

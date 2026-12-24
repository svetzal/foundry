//! What the owner lets this daemon's executive do without being asked.
use super::FoundryService;
use serde::Deserialize;
use tonic::Status;

/// `executive-policy.json`, beside the ledger. Every field is optional.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ExecutivePolicy {
    /// Repair work and decide escalations under standing authority.
    pub self_heal: bool,
    pub self_heal_excluded_projects: Vec<String>,
    /// Most executive repairs waiting or running at once.
    pub max_active_repairs: usize,
    /// Projects whose campaigns the executive may recheck from settled evidence.
    pub campaign_settlement_recheck_projects: Vec<String>,
}

impl Default for ExecutivePolicy {
    fn default() -> Self {
        Self {
            self_heal: true,
            self_heal_excluded_projects: Vec::new(),
            max_active_repairs: 2,
            campaign_settlement_recheck_projects: Vec::new(),
        }
    }
}

impl ExecutivePolicy {
    pub fn heals(&self, project: &str) -> bool {
        self.self_heal && !self.self_heal_excluded_projects.iter().any(|name| name == project)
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

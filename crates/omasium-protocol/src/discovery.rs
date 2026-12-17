//! Catalog discovery and release-check coverage report helpers (`docs/cli.md`).

use crate::catalog::ActionCatalog;
use crate::types::ActionSpec;
use serde::{Deserialize, Serialize};

/// Reason a shipped UI action failed the release coverage check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncoveredReason {
    /// Action ID is not registered in [`ActionCatalog`].
    MissingFromCatalog,
    /// Action is registered, but marked neither `owner_callable` nor `human_decision_only`.
    NeitherOwnerCallableNorHumanDecision,
}

/// Entry reporting a single shipped UI action that failed coverage verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UncoveredAction {
    pub action_id: String,
    pub reason: UncoveredReason,
}

/// Coverage verification report generated from [`coverage_report`] (`docs/cli.md` Release check #1).
///
/// Every shipped UI action must be either owner-callable through the unified
/// action catalog or explicitly marked as a human-decision-only step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub total_shipped: usize,
    pub owner_callable: Vec<String>,
    pub human_decision_only: Vec<String>,
    pub uncovered: Vec<UncoveredAction>,
}

impl CoverageReport {
    /// Returns `true` iff every shipped UI action is covered (either owner-callable
    /// or documented human-decision-only).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.uncovered.is_empty()
    }
}

/// List all registered public action specifications in the standard catalog.
#[must_use]
pub fn list_actions() -> Vec<ActionSpec> {
    ActionCatalog::standard()
        .list()
        .into_iter()
        .cloned()
        .collect()
}

/// Describe a single action specification from the standard catalog by ID.
#[must_use]
pub fn describe_action(id: &str) -> Option<ActionSpec> {
    ActionCatalog::standard().describe(id).cloned()
}

/// Verify that every shipped UI action is either owner-callable in the standard
/// catalog or explicitly marked as human-decision-only (`docs/cli.md` Release check #1).
#[must_use]
pub fn coverage_report(shipped_ui_actions: &[&str]) -> CoverageReport {
    coverage_report_for_catalog(ActionCatalog::standard(), shipped_ui_actions)
}

/// Run [`coverage_report`] against an explicit [`ActionCatalog`] instance.
#[must_use]
pub fn coverage_report_for_catalog(
    catalog: &ActionCatalog,
    shipped_ui_actions: &[&str],
) -> CoverageReport {
    let mut owner_callable = Vec::new();
    let mut human_decision_only = Vec::new();
    let mut uncovered = Vec::new();

    for &raw_id in shipped_ui_actions {
        match catalog.describe(raw_id) {
            Some(spec) if spec.owner_callable => {
                owner_callable.push(spec.id.to_string());
            }
            Some(spec) if spec.human_decision_only => {
                human_decision_only.push(spec.id.to_string());
            }
            Some(spec) => {
                uncovered.push(UncoveredAction {
                    action_id: spec.id.to_string(),
                    reason: UncoveredReason::NeitherOwnerCallableNorHumanDecision,
                });
            }
            None => {
                uncovered.push(UncoveredAction {
                    action_id: raw_id.to_owned(),
                    reason: UncoveredReason::MissingFromCatalog,
                });
            }
        }
    }

    CoverageReport {
        total_shipped: shipped_ui_actions.len(),
        owner_callable,
        human_decision_only,
        uncovered,
    }
}

//! Profiles (`Main` default + named profiles like `Studio` + ephemeral `Private`)
//! and optional named Workspaces with independent project and desktop links.

use crate::id::{ProfileId, WorkspaceId};
use crate::organization::CleanupPolicy;
use serde::{Deserialize, Serialize};

/// Name of the built-in default human profile.
pub const DEFAULT_PROFILE_NAME: &str = "Main";

/// Security & storage boundary classification of a browser profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileKind {
    /// Persistent human profile backed by a dedicated per-profile storage root.
    Human,
    /// Ephemeral private session profile with no persistent cookies or restore record.
    Private,
}

/// Browser profile entity (`Main`, `Studio`, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    pub kind: ProfileKind,
    /// Dedicated storage subdirectory key for persistent human profiles (`None` for private).
    pub storage_key: Option<String>,
    pub is_default: bool,
}

/// Optional metadata links connecting a workspace to external developer contexts.
///
/// Links are labels and destinations only — adding a project link grants no
/// access to the repository, T3 session, or browser (`docs/implementation.md`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLink {
    pub git_repo: Option<String>,
    pub t3_project: Option<String>,
    pub dev_machine: Option<String>,
}

/// Optional device-local Hyprland/compositor placement hint for a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopMapping {
    pub display: Option<String>,
    pub slot: Option<u32>,
}

/// Optional named browser workspace (e.g. `Reading`, `shell`, `ginger`).
///
/// Ordinary browsing works with zero workspaces. When used, a workspace groups
/// pins, folders, optional project links, and an optional profile assignment
/// (`None` inherits `Main`). Changing `assigned_profile_id` affects only newly
/// created tabs — existing tabs preserve their actual `profile_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    pub assigned_profile_id: Option<ProfileId>,
    pub project_link: Option<ProjectLink>,
    pub desktop_mapping: Option<DesktopMapping>,
    pub cleanup_override: Option<CleanupPolicy>,
}

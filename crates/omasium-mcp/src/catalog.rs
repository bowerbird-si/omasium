//! Dynamic translation between the canonical `omasium-protocol` [`ActionCatalog`]
//! and MCP tool/resource definitions, preserving authority scoping and valid
//! JSON Schema generation (`docs/cli.md`).

use crate::protocol::{McpTool, ToolAnnotations};
use omasium_broker::CallerSummary;
use omasium_protocol::{
    ActionCatalog, ActionId, ActionIdError, ActionRequest, ActionSpec, ApprovalMode,
    AuthorityRequirement, ConfirmationRule, PROTOCOL_VERSION, ParamSpec, ParamType,
    SessionCapabilities, TargetKind, TargetRef,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use thiserror::Error;

/// Honest visibility/authorization posture of a tool for the current MCP session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccess {
    /// Caller holds authority to invoke this action (subject to live target scope).
    Granted,
    /// Action is grant-eligible, but this session does NOT currently hold an active
    /// grant; calling requires human approval (`request_approval: true` or
    /// `supervision.request_grant`).
    ApprovalRequired,
    /// Action always requires explicit human confirmation in trusted browser chrome
    /// (`PendingDecision`); never auto-approved.
    HumanDecisionOnly,
    /// Strictly owner-only / forbidden to external callers.
    DeniedOwnerOnly,
}

/// Errors raised when validating MCP `tools/call` parameters against the catalog.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ToolCallParamError {
    #[error("invalid tool/action name '{name}': {source}")]
    InvalidActionName {
        name: String,
        #[source]
        source: ActionIdError,
    },
    #[error("tool call 'arguments' must be a JSON object")]
    ArgumentsNotObject,
    #[error("invalid 'target' object: {0}")]
    InvalidTarget(String),
    #[error("invalid '{field}' parameter: {message}")]
    InvalidControlField {
        field: &'static str,
        message: String,
    },
}

/// Canonical MCP tool name for an [`ActionId`] (exact 1:1 parity with `omasium-ctl`).
#[must_use]
pub fn tool_name_for_action(id: &ActionId) -> String {
    id.as_str().to_owned()
}

/// Resolve an MCP tool name back into a validated [`ActionId`].
pub fn action_id_from_tool_name(name: &str) -> Result<ActionId, ActionIdError> {
    ActionId::try_new(name)
}

/// Returns `true` for actions strictly prohibited for non-owner callers
/// (`note.*`, `notes.*`, `ext.*`, `vault.*`, `setup.vault`, `auth.*`, Private windows,
/// `shield.*`, `route.*`, `peek.*`, `panel.*`, `supervision.decision_*`, and all
/// `OwnerOnly` / `HumanDecisionOnly` actions).
#[must_use]
pub fn is_hard_forbidden_for_external(spec: &ActionSpec) -> bool {
    spec.forbids_external_clients
        || matches!(
            spec.authority,
            AuthorityRequirement::OwnerOnly | AuthorityRequirement::HumanDecisionOnly
        )
        || matches!(
            spec.id.domain_prefix(),
            "note"
                | "notes"
                | "ext"
                | "vault"
                | "auth"
                | "setup"
                | "shield"
                | "route"
                | "peek"
                | "panel"
                | "shell"
        )
        || spec.id.as_str() == "window.open_private"
        || spec.id.as_str() == "supervision.decision_approve"
        || spec.id.as_str() == "supervision.decision_deny"
}

/// Whether `spec` should appear in `tools/list` for `caller`.
///
/// Owner-only, private-window, notes, extensions, vault, and auth actions are
/// never advertised as callable tools to external clients, `OrganizeGrant`, or
/// `Loan` sessions.
#[must_use]
pub fn is_tool_visible_for_caller(spec: &ActionSpec, caller: &CallerSummary) -> bool {
    match caller.kind.as_str() {
        "owner" => true,
        "organize_grant" => {
            spec.authority == AuthorityRequirement::PublicDiscovery
                || (spec.allows_organize_grant && !is_hard_forbidden_for_external(spec))
        }
        "loan" => {
            spec.authority == AuthorityRequirement::PublicDiscovery
                || (spec.allows_loan && !is_hard_forbidden_for_external(spec))
        }
        // Default fail-closed posture for `external_client` and any unknown non-owner kind.
        _ => !is_hard_forbidden_for_external(spec),
    }
}

/// Compute the honest [`ToolAccess`] classification for `spec` under `caller`
/// and optional live [`SessionCapabilities`].
#[must_use]
pub fn tool_access_for_session(
    spec: &ActionSpec,
    caller: &CallerSummary,
    session_caps: Option<&SessionCapabilities>,
) -> ToolAccess {
    if spec.authority == AuthorityRequirement::PublicDiscovery {
        return ToolAccess::Granted;
    }

    match caller.kind.as_str() {
        "owner" => {
            if spec.human_decision_only
                || spec.authority == AuthorityRequirement::HumanDecisionOnly
                || spec.confirmation == ConfirmationRule::HumanDecisionOnly
            {
                ToolAccess::HumanDecisionOnly
            } else {
                ToolAccess::Granted
            }
        }
        "organize_grant" => {
            if is_hard_forbidden_for_external(spec) || !spec.allows_organize_grant {
                ToolAccess::DeniedOwnerOnly
            } else {
                ToolAccess::Granted
            }
        }
        "loan" => {
            if is_hard_forbidden_for_external(spec) || !spec.allows_loan {
                ToolAccess::DeniedOwnerOnly
            } else {
                ToolAccess::Granted
            }
        }
        _ => {
            if is_hard_forbidden_for_external(spec) {
                return ToolAccess::DeniedOwnerOnly;
            }
            if spec.id.as_str() == "supervision.status" {
                return ToolAccess::Granted;
            }
            if matches!(
                spec.id.as_str(),
                "supervision.request_grant" | "supervision.request_loan"
            ) {
                return ToolAccess::ApprovalRequired;
            }
            let explicitly_granted = session_caps.is_some_and(|caps| {
                caps.granted_actions
                    .iter()
                    .any(|granted| granted == spec.id.as_str())
            });
            if explicitly_granted {
                ToolAccess::Granted
            } else {
                ToolAccess::ApprovalRequired
            }
        }
    }
}

/// Generate a valid JSON Schema `inputSchema` object directly from an [`ActionSpec`].
#[must_use]
pub fn build_input_schema(spec: &ActionSpec, caller_is_owner: bool) -> Value {
    let mut properties = Map::new();
    let mut required_names: Vec<String> = Vec::new();
    let mut seen_required: BTreeSet<String> = BTreeSet::new();

    // 1. Add declared action parameters from `ActionCatalog`.
    for param in &spec.params {
        properties.insert(param.name.clone(), param_spec_to_schema(param));
        if param.required && seen_required.insert(param.name.clone()) {
            required_names.push(param.name.clone());
        }
    }

    // 2. Add applicable flat target properties matching `TargetRef` + `omasium-ctl`.
    let mut has_target_fields = false;
    for target_kind in &spec.targets {
        match target_kind {
            TargetKind::Window => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "window_id",
                    json!({ "type": "string", "description": "Target stable WindowId" }),
                );
            }
            TargetKind::Tab | TargetKind::Pane => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "window_id",
                    json!({ "type": "string", "description": "Optional source window containing this tab" }),
                );
                insert_default_prop(
                    &mut properties,
                    "tab_id",
                    json!({ "type": "string", "description": "Target stable TabId" }),
                );
                insert_default_prop(
                    &mut properties,
                    "document_id",
                    json!({
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional expected DocumentId for staleness protection"
                    }),
                );
            }
            TargetKind::Workspace => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "workspace_id",
                    json!({ "type": "string", "description": "Target stable WorkspaceId" }),
                );
            }
            TargetKind::Profile => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "profile_id",
                    json!({ "type": "string", "description": "Target ProfileId" }),
                );
            }
            TargetKind::Folder => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "folder_id",
                    json!({ "type": "string", "description": "Target stable FolderId" }),
                );
            }
            TargetKind::Pin | TargetKind::GlobalPin => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "pin_id",
                    json!({ "type": "string", "description": "Target stable PinId" }),
                );
            }
            TargetKind::SplitPair => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "split_pair_id",
                    json!({ "type": "string", "description": "Target SplitPairId" }),
                );
            }
            TargetKind::Batch => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "batch_id",
                    json!({ "type": "string", "description": "Target organization BatchId" }),
                );
            }
            TargetKind::Host => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "host",
                    json!({ "type": "string", "description": "Target hostname" }),
                );
            }
            TargetKind::Session => {
                has_target_fields = true;
                insert_default_prop(
                    &mut properties,
                    "session_id",
                    json!({ "type": "string", "description": "Target SessionId" }),
                );
            }
            TargetKind::None
            | TargetKind::Browser
            | TargetKind::Bookmark
            | TargetKind::ReadingItem
            | TargetKind::Note
            | TargetKind::Download
            | TargetKind::Extension
            | TargetKind::RouteRule
            | TargetKind::Grant => {}
        }
    }

    if has_target_fields {
        if caller_is_owner {
            insert_default_prop(
                &mut properties,
                "use_focused",
                json!({
                    "type": "boolean",
                    "description": "Owner-only convenience flag targeting the currently focused window or tab"
                }),
            );
        }
        insert_default_prop(
            &mut properties,
            "target",
            build_target_ref_schema(caller_is_owner),
        );
    }

    // 3. Add canonical request envelope options shared with `omasium-ctl`.
    insert_default_prop(
        &mut properties,
        "request_id",
        json!({
            "type": "string",
            "description": "Optional caller correlation ID echoed in the broker response"
        }),
    );
    insert_default_prop(
        &mut properties,
        "timeout_ms",
        json!({
            "type": "integer",
            "minimum": 1,
            "description": "Optional per-request deadline in milliseconds"
        }),
    );

    if spec.authority != AuthorityRequirement::PublicDiscovery {
        insert_default_prop(
            &mut properties,
            "dry_run",
            json!({
                "type": "boolean",
                "description": "Preview without mutating live browser state where supported"
            }),
        );
        if !is_hard_forbidden_for_external(spec)
            && spec.confirmation == ConfirmationRule::ExternalApproval
        {
            insert_default_prop(
                &mut properties,
                "request_approval",
                json!({
                    "type": "boolean",
                    "description": "Queue a PendingDecision human prompt instead of immediate denial when ungranted"
                }),
            );
        }
    }

    let mut schema = Map::new();
    schema.insert("type".to_owned(), Value::String("object".to_owned()));
    schema.insert("properties".to_owned(), Value::Object(properties));
    if !required_names.is_empty() {
        schema.insert(
            "required".to_owned(),
            Value::Array(required_names.into_iter().map(Value::String).collect()),
        );
    }
    Value::Object(schema)
}

fn insert_default_prop(map: &mut Map<String, Value>, key: &str, schema: Value) {
    map.entry(key.to_owned()).or_insert(schema);
}

const TARGET_IDS: &[(&str, &str)] = &[
    ("window_id", "Target WindowId"),
    ("tab_id", "Target TabId"),
    ("workspace_id", "Target WorkspaceId"),
    ("profile_id", "Target ProfileId"),
    ("folder_id", "Target FolderId"),
    ("pin_id", "Target PinId"),
    ("split_pair_id", "Target SplitPairId"),
    ("batch_id", "Target BatchId"),
    ("host", "Target hostname"),
    ("session_id", "Target SessionId"),
];

fn build_target_ref_schema(caller_is_owner: bool) -> Value {
    let mut props = Map::new();
    for &(name, desc) in TARGET_IDS {
        props.insert(
            name.to_owned(),
            json!({ "type": "string", "description": desc }),
        );
    }
    props.insert(
        "document_id".to_owned(),
        json!({ "type": "integer", "minimum": 0, "description": "Expected DocumentId" }),
    );
    if caller_is_owner {
        props.insert(
            "use_focused".to_owned(),
            json!({ "type": "boolean", "description": "Owner-only focused target convenience" }),
        );
    }
    json!({
        "type": "object",
        "description": "Source target. For tab.attach and tab.move, pass the destination window_id outside target.",
        "additionalProperties": false,
        "properties": Value::Object(props),
    })
}

fn param_spec_to_schema(param: &ParamSpec) -> Value {
    let mut obj = Map::new();
    match param.param_type {
        ParamType::String => {
            obj.insert("type".to_owned(), json!("string"));
        }
        ParamType::Integer => {
            obj.insert("type".to_owned(), json!("integer"));
        }
        ParamType::Float => {
            obj.insert("type".to_owned(), json!("number"));
        }
        ParamType::Boolean => {
            obj.insert("type".to_owned(), json!("boolean"));
        }
        ParamType::StringList => {
            obj.insert("type".to_owned(), json!("array"));
            obj.insert("items".to_owned(), json!({ "type": "string" }));
        }
        ParamType::Object => {
            obj.insert("type".to_owned(), json!("object"));
        }
        ParamType::Array => {
            obj.insert("type".to_owned(), json!("array"));
        }
    }
    obj.insert("description".to_owned(), json!(param.description));
    if let Some(default_value) = &param.default_value {
        obj.insert("default".to_owned(), default_value.clone());
    }
    Value::Object(obj)
}

fn build_tool_annotations(spec: &ActionSpec) -> ToolAnnotations {
    let id = spec.id.as_str();
    let is_read_only = spec.authority == AuthorityRequirement::PublicDiscovery
        || spec.authority == AuthorityRequirement::SessionRead
        || id.ends_with(".list")
        || id.ends_with(".status")
        || id.ends_with(".snapshot")
        || id.ends_with(".ui_tree")
        || id.ends_with(".origin")
        || id.ends_with(".read_text")
        || id.ends_with(".canvas_view")
        || id.ends_with(".extract_markdown")
        || id.ends_with(".path")
        || id.ends_with(".read")
        || id.ends_with(".search")
        || id.ends_with(".test")
        || id.ends_with(".passkey_check")
        || id == "setup.vault";

    let is_destructive = id.ends_with(".close")
        || id.ends_with(".close_children")
        || id.ends_with(".delete")
        || id.ends_with(".remove")
        || id.ends_with(".unpair");

    ToolAnnotations {
        read_only_hint: Some(is_read_only),
        destructive_hint: Some(is_destructive),
        idempotent_hint: Some(is_read_only),
        open_world_hint: Some(false),
    }
}

/// Convert a single [`ActionSpec`] into an [`McpTool`] with honest authority
/// descriptions and structured metadata for `caller`.
#[must_use]
pub fn action_spec_to_mcp_tool(
    spec: &ActionSpec,
    caller: &CallerSummary,
    session_caps: Option<&SessionCapabilities>,
) -> McpTool {
    let access = tool_access_for_session(spec, caller, session_caps);
    let caller_is_owner = caller.kind == "owner";

    let base_desc = if spec.description.is_empty() {
        spec.summary.clone()
    } else {
        spec.description.clone()
    };

    let description = match access {
        ToolAccess::Granted => base_desc,
        ToolAccess::ApprovalRequired => format!(
            "{base_desc} [Requires human approval — not currently granted to this session; pass request_approval=true or call supervision.request_grant]"
        ),
        ToolAccess::HumanDecisionOnly => format!(
            "{base_desc} [Human decision required in trusted browser chrome — returns pending_decision with decision_id]"
        ),
        ToolAccess::DeniedOwnerOnly => {
            format!("{base_desc} [Owner-only — strictly denied to external clients]")
        }
    };

    let meta = json!({
        "omasium": {
            "protocol_version": PROTOCOL_VERSION,
            "action_id": spec.id,
            "domain": spec.domain,
            "authority": spec.authority,
            "confirmation": spec.confirmation,
            "private_window_policy": spec.private_window_policy,
            "availability": spec.availability,
            "forbids_external_clients": spec.forbids_external_clients,
            "allows_organize_grant": spec.allows_organize_grant,
            "allows_loan": spec.allows_loan,
            "cancellable": spec.cancellable,
            "access": access,
        }
    });

    McpTool {
        name: tool_name_for_action(&spec.id),
        description,
        input_schema: build_input_schema(spec, caller_is_owner),
        annotations: Some(build_tool_annotations(spec)),
        meta: Some(meta),
    }
}

/// Dynamically generate the MCP `tools/list` entries from `catalog`, filtered
/// and honestly annotated for the bound broker caller & live capabilities.
#[must_use]
pub fn list_tools_for_session(
    catalog: &ActionCatalog,
    caller: &CallerSummary,
    session_caps: Option<&SessionCapabilities>,
) -> Vec<McpTool> {
    catalog
        .list()
        .into_iter()
        .filter(|spec| is_tool_visible_for_caller(spec, caller))
        .map(|spec| action_spec_to_mcp_tool(spec, caller, session_caps))
        .collect()
}

/// Generate MCP tool definitions for every public action in `catalog` (used by
/// `--print-tools` offline discovery and catalog parity verification).
#[must_use]
pub fn list_all_catalog_tools(catalog: &ActionCatalog) -> Vec<McpTool> {
    let owner_preview = CallerSummary {
        kind: "owner".to_owned(),
        id: "catalog-preview".to_owned(),
        label: None,
    };
    catalog
        .list()
        .into_iter()
        .map(|spec| action_spec_to_mcp_tool(spec, &owner_preview, None))
        .collect()
}

/// Build the JSON payload returned by `resources/read` on `omasium://catalog/actions`,
/// strictly scoped to this session's authority visibility.
#[must_use]
pub fn catalog_resource_payload(
    catalog: &ActionCatalog,
    caller: &CallerSummary,
    session_caps: Option<&SessionCapabilities>,
) -> Value {
    let actions: Vec<Value> = catalog
        .list()
        .into_iter()
        .filter(|spec| is_tool_visible_for_caller(spec, caller))
        .map(|spec| {
            let access = tool_access_for_session(spec, caller, session_caps);
            json!({
                "id": spec.id,
                "domain": spec.domain,
                "summary": spec.summary,
                "description": spec.description,
                "targets": spec.targets,
                "authority": spec.authority,
                "confirmation": spec.confirmation,
                "private_window_policy": spec.private_window_policy,
                "availability": spec.availability,
                "cancellable": spec.cancellable,
                "access": access,
                "params": spec.params,
                "emitted_events": spec.emitted_events,
            })
        })
        .collect();

    json!({
        "protocol_version": PROTOCOL_VERSION,
        "caller": caller,
        "count": actions.len(),
        "actions": actions,
    })
}

/// Translate an MCP `tools/call` invocation into a canonical [`ActionRequest`]
/// matching `omasium-ctl`'s broker contract.
pub fn build_action_request_from_tool_call(
    tool_name: &str,
    arguments: Option<Value>,
    default_request_id: String,
    catalog: &ActionCatalog,
) -> Result<ActionRequest, ToolCallParamError> {
    let action_id = action_id_from_tool_name(tool_name).map_err(|source| {
        ToolCallParamError::InvalidActionName {
            name: tool_name.to_owned(),
            source,
        }
    })?;

    let mut arg_map = match arguments {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(ToolCallParamError::ArgumentsNotObject),
    };

    let spec = catalog.get(&action_id);
    let target = extract_target(&mut arg_map, spec)?;

    let request_id = match arg_map.remove("request_id") {
        None | Some(Value::Null) => default_request_id,
        Some(Value::String(s)) if !s.trim().is_empty() => s,
        Some(_) => {
            return Err(ToolCallParamError::InvalidControlField {
                field: "request_id",
                message: "must be a non-empty string".to_owned(),
            });
        }
    };

    let declares_timeout_ms = spec.is_some_and(|s| s.params.iter().any(|p| p.name == "timeout_ms"));
    let timeout_ms = match arg_map.get("timeout_ms") {
        None | Some(Value::Null) => {
            arg_map.remove("timeout_ms");
            None
        }
        Some(Value::Number(n)) => match n.as_u64() {
            Some(ms) if ms > 0 => {
                if !declares_timeout_ms {
                    arg_map.remove("timeout_ms");
                }
                Some(ms)
            }
            _ => {
                return Err(ToolCallParamError::InvalidControlField {
                    field: "timeout_ms",
                    message: "must be a positive integer".to_owned(),
                });
            }
        },
        Some(_) => {
            return Err(ToolCallParamError::InvalidControlField {
                field: "timeout_ms",
                message: "must be a positive integer".to_owned(),
            });
        }
    };

    let request_approval = match arg_map.remove("request_approval") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => b,
        Some(_) => {
            return Err(ToolCallParamError::InvalidControlField {
                field: "request_approval",
                message: "must be a boolean".to_owned(),
            });
        }
    };

    let declares_dry_run = spec.is_some_and(|s| s.params.iter().any(|p| p.name == "dry_run"));
    let dry_run = match arg_map.get("dry_run") {
        None | Some(Value::Null) => {
            arg_map.remove("dry_run");
            false
        }
        Some(Value::Bool(b)) => {
            let val = *b;
            if !declares_dry_run {
                arg_map.remove("dry_run");
            }
            val
        }
        Some(_) => {
            return Err(ToolCallParamError::InvalidControlField {
                field: "dry_run",
                message: "must be a boolean".to_owned(),
            });
        }
    };

    let mut req = ActionRequest::new(request_id, action_id)
        .with_target(target)
        .with_args(Value::Object(arg_map))
        .with_dry_run(dry_run)
        .with_approval_mode(if request_approval {
            ApprovalMode::RequestApproval
        } else {
            ApprovalMode::EnforceOnly
        });
    if let Some(ms) = timeout_ms {
        req = req.with_timeout_ms(ms);
    }

    Ok(req)
}

// A declared action parameter (e.g. the destination of tab.attach) is
// independent of the source target. Never silently override an explicit guard.
fn extract_target(
    args: &mut Map<String, Value>,
    spec: Option<&ActionSpec>,
) -> Result<TargetRef, ToolCallParamError> {
    let mut fields = match args.remove("target") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        _ => {
            return Err(ToolCallParamError::InvalidTarget(
                "expected an object".into(),
            ));
        }
    };
    let keys = TARGET_IDS
        .iter()
        .map(|&(key, _)| key)
        .chain(["document_id", "use_focused"]);
    for key in fields.keys() {
        if !keys.clone().any(|name| name == key) {
            return Err(ToolCallParamError::InvalidTarget(format!(
                "unknown target field {key}"
            )));
        }
    }
    for key in keys {
        let declared = spec.is_some_and(|s| s.params.iter().any(|p| p.name == key));
        if !declared && let Some(value) = args.remove(key) {
            if fields.get(key).is_some_and(|nested| *nested != value) {
                return Err(ToolCallParamError::InvalidControlField {
                    field: key,
                    message: "conflicts with explicit target".into(),
                });
            }
            fields.insert(key.into(), value);
        }
        if let Some(value) = fields.get(key) {
            let valid = match key {
                "document_id" => value.is_u64(),
                "use_focused" => value.is_boolean(),
                _ => value.as_str().is_some_and(|v| !v.trim().is_empty()),
            };
            if !valid {
                return Err(ToolCallParamError::InvalidControlField {
                    field: key,
                    message: "invalid or empty target field".into(),
                });
            }
        }
    }
    serde_json::from_value(Value::Object(fields))
        .map_err(|e| ToolCallParamError::InvalidTarget(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: &str, args: Value) -> Result<ActionRequest, ToolCallParamError> {
        build_action_request_from_tool_call(
            action,
            Some(args),
            "test".into(),
            ActionCatalog::standard(),
        )
    }

    #[test]
    fn separate_source_guards_from_action_parameters() {
        for action in ["tab.attach", "tab.move"] {
            let req = request(
                action,
                json!({"tab_id":"t1", "target":{"window_id":"w1"}, "window_id":"w2"}),
            )
            .unwrap();
            assert_eq!(req.target.tab_id.as_deref(), Some("t1"));
            assert_eq!(req.target.window_id.as_deref(), Some("w1"));
            assert_eq!(req.args, json!({"window_id":"w2"}));
            assert_eq!(
                request(action, json!({"tab_id":"t1","window_id":"w2"}))
                    .unwrap()
                    .target
                    .window_id,
                None
            );
        }
        let req = request(
            "page.snapshot",
            json!({"target":{"document_id":1},"document_id":1, "window_id":"w1","tab_id":"t1"}),
        )
        .unwrap();
        assert_eq!(req.target.window_id.as_deref(), Some("w1"));
        assert_eq!(req.target.document_id, Some(1));
        assert_eq!(req.args, json!({}));
    }

    #[test]
    fn reject_ambiguous_or_malformed_targets() {
        for args in [
            json!({"tab_id":"t1","target":{"tab_id":"t2"}}),
            json!({"use_focused":true,"target":{"use_focused":false}}),
            json!({"document_id":1,"target":{"document_id":2}}),
            json!({"target":{"tab":"t1"}}),
            json!({"target":{"window_id":" "}}),
            json!({"tab_id":""}),
            json!({"target":{"document_id":-1}}),
        ] {
            assert!(request("page.snapshot", args.clone()).is_err(), "{args}");
        }
    }
}

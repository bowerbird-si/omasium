//! Pure-Rust 4-stage External Link (`xdg-open`) Pipeline, built-in OAuth/SSO
//! Callback Guard, and Declarative Lua + `routing.toml` Site Routing Engine
//! (`BWB-1680`–`BWB-1684`, `docs/routing-peek.md`).

pub mod error;
pub mod hygiene;
pub mod matcher;
pub mod oauth;
pub mod pipeline;
pub mod toml_store;

pub use error::RoutingError;
pub use hygiene::{
    BounceUnwrapStep, HygieneResult, MAX_UNWRAP_HOPS, is_tracking_param, run_stage1_hygiene,
};
pub use matcher::{
    EffectiveRule, MatchTarget, MatchedRuleInfo, RuleSource, evaluate_first_match, glob_match,
    matches_host, matches_path, matches_scheme, matches_source_app, merge_rules_by_precedence,
    rule_matches,
};
pub use oauth::{OAuthMatch, OAuthTriggerKind, detect_oauth_handshake, is_loopback_host};
pub use pipeline::{
    CROSS_PROFILE_TOAST_DURATION_MS, CrossProfileToast, DestinationCandidate, ExternalLinkRequest,
    InternalRouteHint, OAuthGuardTrace, OpenTabInfo, OpenWindowInfo, ProfileChooserCandidate,
    ResolutionTrace, RouteDecision, RouteExplanation, RoutingContext, RoutingEngine,
    RuleMatchTrace,
};
pub use toml_store::{
    OneClickRulePlan, ROUTING_TOML_VERSION, RoutingTomlStore, SiteRuleScope, StoredRoutingRule,
    build_site_rule_for_url, format_lua_rule_snippet, plan_one_click_site_rule, validate_rule,
};

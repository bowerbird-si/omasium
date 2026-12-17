//! Stage 3: First-match-wins declarative Site Routing Rule matcher
//! (`docs/routing-peek.md` §4, `BWB-1682`).
//!
//! Matches unwrapped `host` (exact or wildcard glob `*.figma.com`), `path`
//! (segment-boundary prefix or glob `/ginger/*`), optional `source_app`
//! (Hyprland caller window class), and `scheme`, evaluating `config.lua`
//! `routing.rules` strictly above `~/.config/omasium/routing.toml`.

use crate::toml_store::StoredRoutingRule;
use omasium_config::RoutingRuleConfig;
use serde::{Deserialize, Serialize};

/// Origin and precedence layer of a routing rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum RuleSource {
    /// Declared in `~/.config/omasium/config.lua` (`routing.rules`, higher precedence).
    LuaConfig { index: usize },
    /// Persisted in `~/.config/omasium/routing.toml` (1-click UI / CLI rules, lower precedence).
    RoutingToml { id: String, index: usize },
}

/// Combined effective routing rule evaluated in precedence order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveRule {
    pub source: RuleSource,
    pub rule: RoutingRuleConfig,
}

/// Summary of the winning routing rule in Stage 3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedRuleInfo {
    pub source: RuleSource,
    pub rule: RoutingRuleConfig,
}

/// Normalized target attributes tested against declarative routing rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchTarget<'a> {
    pub scheme: &'a str,
    pub host: Option<&'a str>,
    pub path: &'a str,
    pub source_app: Option<&'a str>,
}

/// Build the unified first-match-wins rule list with `config.lua` strictly ahead
/// of `routing.toml` (`docs/routing-peek.md` §4).
#[must_use]
pub fn merge_rules_by_precedence(
    lua_rules: &[RoutingRuleConfig],
    toml_rules: &[StoredRoutingRule],
) -> Vec<EffectiveRule> {
    let mut merged = Vec::with_capacity(lua_rules.len() + toml_rules.len());
    for (index, rule) in lua_rules.iter().enumerate() {
        merged.push(EffectiveRule {
            source: RuleSource::LuaConfig { index },
            rule: rule.clone(),
        });
    }
    for (index, stored) in toml_rules.iter().enumerate() {
        merged.push(EffectiveRule {
            source: RuleSource::RoutingToml {
                id: stored.id.clone(),
                index,
            },
            rule: stored.to_config_rule(),
        });
    }
    merged
}

/// Evaluate merged rules in first-match-wins order, returning the winning rule
/// together with `(evaluated_lua_rules, evaluated_toml_rules)` counters.
#[must_use]
pub fn evaluate_first_match(
    lua_rules: &[RoutingRuleConfig],
    toml_rules: &[StoredRoutingRule],
    target: &MatchTarget<'_>,
) -> (Option<MatchedRuleInfo>, usize, usize) {
    let mut evaluated_lua = 0usize;
    for (index, rule) in lua_rules.iter().enumerate() {
        evaluated_lua += 1;
        if rule_matches(rule, target) {
            return (
                Some(MatchedRuleInfo {
                    source: RuleSource::LuaConfig { index },
                    rule: rule.clone(),
                }),
                evaluated_lua,
                0,
            );
        }
    }

    let mut evaluated_toml = 0usize;
    for (index, stored) in toml_rules.iter().enumerate() {
        evaluated_toml += 1;
        let rule = stored.to_config_rule();
        if rule_matches(&rule, target) {
            return (
                Some(MatchedRuleInfo {
                    source: RuleSource::RoutingToml {
                        id: stored.id.clone(),
                        index,
                    },
                    rule,
                }),
                evaluated_lua,
                evaluated_toml,
            );
        }
    }

    (None, evaluated_lua, evaluated_toml)
}

/// Check whether all specified matcher fields on `rule` match `target`.
#[must_use]
pub fn rule_matches(rule: &RoutingRuleConfig, target: &MatchTarget<'_>) -> bool {
    if rule.host.is_none()
        && rule.path.is_none()
        && rule.source_app.is_none()
        && rule.scheme.is_none()
    {
        return false;
    }

    if let Some(scheme_pat) = rule.scheme.as_deref()
        && !matches_scheme(scheme_pat, target.scheme)
    {
        return false;
    }

    if let Some(host_pat) = rule.host.as_deref() {
        let Some(host) = target.host else {
            return false;
        };
        if !matches_host(host_pat, host) {
            return false;
        }
    }

    if let Some(path_pat) = rule.path.as_deref()
        && !matches_path(path_pat, target.path)
    {
        return false;
    }

    if let Some(app_pat) = rule.source_app.as_deref()
        && !matches_source_app(app_pat, target.source_app)
    {
        return false;
    }

    true
}

/// Match a URL scheme (case-insensitive, stripping optional trailing `:`).
#[must_use]
pub fn matches_scheme(pattern: &str, scheme: &str) -> bool {
    let pat = pattern.trim().trim_end_matches(':');
    if pat.is_empty() {
        return false;
    }
    if pat.contains(['*', '?']) {
        glob_match(pat, scheme.trim(), true)
    } else {
        pat.eq_ignore_ascii_case(scheme.trim())
    }
}

/// Match a hostname by exact equality or wildcard glob (e.g. `*.figma.com`),
/// case-insensitively with trailing FQDN dots normalized.
#[must_use]
pub fn matches_host(pattern: &str, host: &str) -> bool {
    let pat = pattern.trim().trim_end_matches('.');
    let h = host.trim().trim_end_matches('.');
    if pat.is_empty() || h.is_empty() {
        return false;
    }
    if pat.contains(['*', '?']) {
        glob_match(pat, h, true)
    } else {
        pat.eq_ignore_ascii_case(h)
    }
}

/// Match a URL path by wildcard glob (e.g. `/ginger/*`) or segment-boundary prefix
/// (e.g. `/ginger` matches `/ginger` and `/ginger/api`, but NOT `/gingerbread`).
#[must_use]
pub fn matches_path(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let effective_path = if path.is_empty() { "/" } else { path };

    if pat.contains(['*', '?']) {
        return glob_match(pat, effective_path, false);
    }

    if pat == "/" {
        return effective_path.starts_with('/');
    }

    let norm_pat = pat.trim_end_matches('/');
    if effective_path == norm_pat {
        return true;
    }
    effective_path
        .strip_prefix(norm_pat)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Match an optional Hyprland caller window class (`source_app`), case-insensitively
/// with wildcard glob support.
#[must_use]
pub fn matches_source_app(pattern: &str, source_app: Option<&str>) -> bool {
    let Some(app) = source_app.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if pat.contains(['*', '?']) {
        glob_match(pat, app, true)
    } else {
        pat.eq_ignore_ascii_case(app)
    }
}

/// Deterministic linear-memory wildcard glob matcher (`*` = 0+ chars, `?` = 1 char)
/// immune to exponential backtracking.
#[must_use]
pub fn glob_match(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let p: Vec<char> = if case_insensitive {
        pattern.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        pattern.chars().collect()
    };
    let t: Vec<char> = if case_insensitive {
        text.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        text.chars().collect()
    };

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

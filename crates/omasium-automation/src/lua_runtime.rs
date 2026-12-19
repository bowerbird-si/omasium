//! Playwright-shaped sandboxed Lua 5.4 workflow runtime (`omasium run`,
//! `docs/cli.md`) with bounded memory/instruction budgets, text-only chunk
//! loading, immediate takeover/revocation/deadline cancellation via Lua
//! instruction hooks, `omasium-broker` authority enforcement, `omasium-extract`
//! Markdown extraction, race-free `expect_*` waiters, network `page:route`,
//! gated `page:eval`, and `~/.config/omasium/workflows/*.lua` discovery.

use crate::actionability::{
    ActionOptions, ActionabilityEngine, PageBackend, ScreenshotOptions, WaitState,
};
use crate::authority::{BrokerDispatcher, SessionAuthority, action_response_to_result};
use crate::error::{AutomationError, CancelReason, CancelToken};
use crate::locator::{FrameLocator, Locator, LocatorFilter, RoleOptions, TextMatcher};
use crate::network::{
    AbortReason, NetworkRequest, PageEvent, RouteAction, RouteHandler, RouteId, UrlPattern,
};
use crate::trace::{TraceBundle, TraceRecorder};
use crate::waiter::{ArmedWait, WaitOptions, wait_for_url};
use mlua::chunk::ChunkMode;
use mlua::{
    Function, HookTriggers, Lua, LuaOptions, LuaSerdeExt, ObjectLike, RegistryKey, StdLib, Table,
    UserData, UserDataMethods, Value, VmState,
};
use omasium_extract::{ExtractMode, ExtractOptions, HeaderFormat, extract_html};
use omasium_protocol::{ActionId, ActionRequest, TargetRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ERR_TAG_PREFIX: &str = "[OMASIUM_ERR:";
const SANDBOX_PREFIX: &str = "OMASIUM_SANDBOX_VIOLATION: ";
const LIMIT_PREFIX: &str = "OMASIUM_RESOURCE_LIMIT: ";
const CANCEL_PREFIX: &str = "OMASIUM_CANCELLED:";

/// Resource and execution limits for a sandboxed Lua 5.4 workflow run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaWorkflowLimits {
    /// Maximum Lua VM heap bytes (default: 32 MiB).
    pub memory_limit_bytes: usize,
    /// Maximum Lua VM instructions executed before aborting (default: 5,000,000).
    pub max_instructions: u64,
    /// Instruction hook polling cadence (default: 500 instructions for fast cancel ack).
    pub hook_step: u32,
    /// Hard wall-clock deadline for the entire workflow run (default: 30 seconds).
    pub wall_timeout_ms: u64,
    /// Default timeout for actionability and `expect_*` waiters when not overridden in Lua.
    pub default_action_timeout_ms: u64,
    /// Poll interval between retries inside actionability / waiters (default: 2 ms).
    pub poll_interval_ms: u64,
}

impl Default for LuaWorkflowLimits {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 32 * 1024 * 1024,
            max_instructions: 5_000_000,
            hook_step: 500,
            wall_timeout_ms: 30_000,
            default_action_timeout_ms: 5_000,
            poll_interval_ms: 2,
        }
    }
}

/// Configuration for executing a Lua 5.4 workflow script.
#[derive(Clone, Debug)]
pub struct LuaWorkflowConfig {
    /// Display/chunk name for error reporting (e.g. `"review.lua"` or `"<stdin>"`).
    pub script_name: String,
    /// Optional explicit tab ID bound via `--tab <id>` (`omasium.tab("current")`).
    pub bound_tab_id: Option<String>,
    /// Resource and timing limits.
    pub limits: LuaWorkflowLimits,
    /// Session identifier recorded in the trace bundle.
    pub session_id: String,
    /// Whether trace network headers/cookies are redacted (default: `true`).
    pub redact_trace_sensitive: bool,
}

impl Default for LuaWorkflowConfig {
    fn default() -> Self {
        Self {
            script_name: "workflow.lua".to_owned(),
            bound_tab_id: None,
            limits: LuaWorkflowLimits::default(),
            session_id: "lua_session".to_owned(),
            redact_trace_sensitive: true,
        }
    }
}

/// Structured result produced by a completed Lua 5.4 workflow (`omasium run`).
#[derive(Clone, Debug)]
pub struct LuaWorkflowResult {
    /// Structured JSON value returned by the Lua script.
    pub value: JsonValue,
    /// Captured `print(...)` log lines (never emitted directly to stdout).
    pub logs: Vec<String>,
    /// Deterministic trace bundle recording actions, screenshots, console, and network entries.
    pub trace: TraceBundle,
    /// Wall-clock runtime in milliseconds.
    pub elapsed_ms: u64,
    /// Estimated Lua instructions executed.
    pub instructions_estimate: u64,
}

/// Discovered user workflow script from `~/.config/omasium/workflows/*.lua`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowEntry {
    /// Canonical command ID registered in palette/CLI/keybindings (`user.<name>`).
    pub id: String,
    /// Slug derived from the filename (`<name>`).
    pub name: String,
    /// Canonical absolute path to the `.lua` file.
    pub path: PathBuf,
    /// Optional summary extracted from leading Lua comment (`--` / `---`).
    pub summary: String,
}

/// Discover `*.lua` workflow scripts inside `dir` (e.g. `~/.config/omasium/workflows/`)
/// and map them to canonical `user.<name>` commands (`docs/cli.md`).
///
/// Rejects symlink escapes outside `dir` and non-regular files.
pub fn discover_workflows(dir: &Path) -> Result<Vec<WorkflowEntry>, AutomationError> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let canonical_root = fs::canonicalize(dir).map_err(|e| {
        AutomationError::Io(format!(
            "failed to canonicalize workflow dir '{}': {e}",
            dir.display()
        ))
    })?;
    if !canonical_root.is_dir() {
        return Err(AutomationError::Io(format!(
            "workflow registry path '{}' is not a directory",
            dir.display()
        )));
    }

    let mut entries = Vec::new();
    let read_dir = fs::read_dir(&canonical_root)
        .map_err(|e| AutomationError::Io(format!("failed reading workflow dir: {e}")))?;

    for item in read_dir {
        let entry = item.map_err(|e| AutomationError::Io(e.to_string()))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("lua") {
            continue;
        }
        let Ok(canonical_file) = fs::canonicalize(&path) else {
            continue;
        };
        if !canonical_file.starts_with(&canonical_root) || !canonical_file.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let normalized_name = stem.to_ascii_lowercase();
        let command_id = format!("user.{normalized_name}");
        if ActionId::try_new(&command_id).is_err() {
            continue;
        }
        let summary = fs::read_to_string(&canonical_file)
            .ok()
            .and_then(|src| extract_workflow_summary(&src))
            .unwrap_or_else(|| format!("User Lua workflow '{normalized_name}'"));
        entries.push(WorkflowEntry {
            id: command_id,
            name: normalized_name,
            path: canonical_file,
            summary,
        });
    }

    entries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(entries)
}

fn extract_workflow_summary(source: &str) -> Option<String> {
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("--- @summary")
            .or_else(|| trimmed.strip_prefix("---"))
            .or_else(|| trimmed.strip_prefix("--"))
        {
            let text = rest.trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        } else {
            break;
        }
    }
    None
}

// -----------------------------------------------------------------------------
// Shared Runtime State (thread-safe backend/broker + single-thread Lua table)
// -----------------------------------------------------------------------------

struct RuntimeCore {
    backend: Arc<Mutex<dyn PageBackend>>,
    broker: Option<Arc<Mutex<dyn BrokerDispatcher>>>,
    authority: SessionAuthority,
    cancel: CancelToken,
    config: LuaWorkflowConfig,
    started_at: Instant,
    trace: RefCell<TraceRecorder>,
    logs: RefCell<Vec<String>>,
    lua_routes: RefCell<HashMap<RouteId, RegistryKey>>,
    next_req_id: RefCell<u64>,
    error_store: RefCell<HashMap<u64, AutomationError>>,
    next_err_id: RefCell<u64>,
}

impl RuntimeCore {
    fn stash_error(&self, err: AutomationError) -> mlua::Error {
        let mut next = self.next_err_id.borrow_mut();
        *next += 1;
        let id = *next;
        let msg = format!("{ERR_TAG_PREFIX}{id}] {err}");
        self.error_store.borrow_mut().insert(id, err);
        mlua::Error::RuntimeError(msg)
    }

    fn take_stashed_error(&self, raw_msg: &str) -> Option<AutomationError> {
        let idx = raw_msg.find(ERR_TAG_PREFIX)?;
        let rest = &raw_msg[idx + ERR_TAG_PREFIX.len()..];
        let end = rest.find(']')?;
        let id = rest[..end].parse::<u64>().ok()?;
        self.error_store.borrow_mut().remove(&id)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn default_action_opts(&self) -> ActionOptions {
        ActionOptions {
            timeout_ms: self.config.limits.default_action_timeout_ms,
            poll_interval_ms: self.config.limits.poll_interval_ms,
            force: false,
            trial: false,
        }
    }

    fn default_wait_opts(&self) -> WaitOptions {
        WaitOptions {
            timeout_ms: self.config.limits.default_action_timeout_ms,
            poll_interval_ms: self.config.limits.poll_interval_ms,
        }
    }

    fn lock_backend(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, dyn PageBackend + 'static>, mlua::Error> {
        self.backend
            .lock()
            .map_err(|_| self.stash_error(AutomationError::Io("backend mutex poisoned".to_owned())))
    }

    fn flush_lua_routes(&self, lua: &Lua, tab_id: &str) -> mlua::Result<()> {
        loop {
            if let Err(err) = self.cancel.check() {
                return Err(self.stash_error(err));
            }

            let pending = {
                let mut backend = self.lock_backend()?;
                backend.pop_pending_route(tab_id)
            };
            let Some(pending) = pending else {
                break;
            };

            let req_table = network_request_to_lua(lua, &pending.request)?;
            let decision_cell: Rc<RefCell<Option<RouteAction>>> = Rc::new(RefCell::new(None));
            let route_ud = lua.create_userdata(LuaRouteHandle {
                request: pending.request.clone(),
                decision: Rc::clone(&decision_cell),
            })?;

            let callback_fn: Option<Function> = {
                let routes = self.lua_routes.borrow();
                routes
                    .get(&pending.route_id)
                    .and_then(|key| lua.registry_value::<Function>(key).ok())
            };

            let action = if let Some(func) = callback_fn {
                let ret: Value = func.call((route_ud, req_table))?;
                if let Some(decided) = decision_cell.borrow_mut().take() {
                    decided
                } else if let Value::Table(tbl) = ret {
                    parse_route_action_table(&tbl)?
                } else {
                    RouteAction::continue_with(None, BTreeMap::new())
                }
            } else {
                RouteAction::continue_with(None, BTreeMap::new())
            };

            let action_label = action.label().to_owned();
            let resp = {
                let mut backend = self.lock_backend()?;
                backend
                    .complete_pending_route(tab_id, pending.pending_id, action)
                    .map_err(|e| self.stash_error(e))?
            };
            self.trace.borrow_mut().record_network(
                tab_id,
                &pending.request,
                &resp,
                Some(action_label),
            );
        }
        Ok(())
    }

    fn resolve_tab_access(
        &self,
        tab_id: &str,
    ) -> Result<crate::actionability::TabMeta, mlua::Error> {
        if let Err(err) = self.cancel.check() {
            return Err(self.stash_error(err));
        }
        let meta = {
            let backend = self.lock_backend()?;
            backend.tab_meta(tab_id).map_err(|e| self.stash_error(e))?
        };
        if let Err(err) = self.authority.check_tab_access(meta.is_private) {
            return Err(self.stash_error(err));
        }
        Ok(meta)
    }
}

/// Execute a Playwright-shaped Lua 5.4 workflow inside a strict sandbox (`omasium run`).
pub fn run_lua_workflow(
    source: &str,
    config: LuaWorkflowConfig,
    backend: Arc<Mutex<dyn PageBackend>>,
    broker: Option<Arc<Mutex<dyn BrokerDispatcher>>>,
    authority: SessionAuthority,
    cancel: CancelToken,
) -> Result<LuaWorkflowResult, AutomationError> {
    cancel.check()?;
    let started_at = Instant::now();
    let limits = config.limits;
    let deadline = started_at + Duration::from_millis(limits.wall_timeout_ms);

    let stdlib = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
    let lua = Lua::new_with(stdlib, LuaOptions::default())
        .map_err(|e| AutomationError::LuaRuntime(format!("failed to create Lua 5.4 VM: {e}")))?;

    lua.set_memory_limit(limits.memory_limit_bytes)
        .map_err(|e| AutomationError::LuaRuntime(format!("failed to set memory limit: {e}")))?;

    // Strip all unsafe or host-escaping globals explicitly (matching omasium-config sandbox).
    let globals = lua.globals();
    for forbidden in [
        "os",
        "io",
        "package",
        "debug",
        "dofile",
        "loadfile",
        "load",
        "loadstring",
        "collectgarbage",
        "require",
        "module",
        "newproxy",
    ] {
        let _ = globals.set(forbidden, Value::Nil);
    }

    let trace = TraceRecorder::new(config.session_id.clone(), 0)
        .with_redaction(config.redact_trace_sensitive);

    let core = Rc::new(RuntimeCore {
        backend,
        broker,
        authority,
        cancel: cancel.clone(),
        config: config.clone(),
        started_at,
        trace: RefCell::new(trace),
        logs: RefCell::new(Vec::new()),
        lua_routes: RefCell::new(HashMap::new()),
        next_req_id: RefCell::new(0),
        error_store: RefCell::new(HashMap::new()),
        next_err_id: RefCell::new(0),
    });

    // Safe print() capturing to `logs` instead of stdout.
    {
        let core_print = Rc::clone(&core);
        let print_fn = lua
            .create_function(move |_, args: mlua::Variadic<Value>| {
                let parts: Vec<String> = args
                    .into_iter()
                    .map(|v| match v {
                        Value::String(s) => s.to_string_lossy(),
                        Value::Nil => "nil".to_owned(),
                        Value::Boolean(b) => b.to_string(),
                        Value::Integer(i) => i.to_string(),
                        Value::Number(n) => n.to_string(),
                        other => format!("<{}>", other.type_name()),
                    })
                    .collect();
                core_print.logs.borrow_mut().push(parts.join("\t"));
                Ok(())
            })
            .map_err(|e| AutomationError::LuaRuntime(e.to_string()))?;
        globals
            .set("print", print_fn)
            .map_err(|e| AutomationError::LuaRuntime(e.to_string()))?;
    }

    // Internal helper supporting Playwright's `page:goto(...)` syntax under Lua 5.4
    // (where `goto` is a reserved keyword).
    globals
        .set(
            "__omasium_goto",
            lua.create_function(|_, args: mlua::Variadic<Value>| {
                let mut iter = args.into_iter();
                let Some(receiver) = iter.next() else {
                    return Err(mlua::Error::RuntimeError(
                        "missing receiver for :goto() call".to_owned(),
                    ));
                };
                let func: Function = match &receiver {
                    Value::UserData(ud) => ud.get("goto")?,
                    Value::Table(tbl) => tbl.get("goto")?,
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "attempt to call method 'goto' on a {} value",
                            other.type_name()
                        )));
                    }
                };
                let mut call_args = Vec::with_capacity(iter.len() + 1);
                call_args.push(receiver);
                call_args.extend(iter);
                func.call::<mlua::MultiValue>(mlua::Variadic::from_iter(call_args))
            })
            .map_err(|e| AutomationError::LuaRuntime(e.to_string()))?,
        )
        .map_err(|e| AutomationError::LuaRuntime(e.to_string()))?;

    install_omasium_api(&lua, Rc::clone(&core)).map_err(|e| map_lua_error(&e, &core))?;

    // Install cancellation + deadline + instruction-budget hook.
    let executed = Arc::new(AtomicU64::new(0));
    let executed_hook = Arc::clone(&executed);
    let cancel_hook = cancel.clone();
    let max_instructions = limits.max_instructions;
    let hook_step = limits.hook_step.max(1);

    lua.set_hook(
        HookTriggers::new().every_nth_instruction(hook_step),
        move |_lua, _debug| {
            if let Some(reason) = cancel_hook.reason() {
                return Err(mlua::Error::RuntimeError(format!(
                    "{CANCEL_PREFIX}{reason}"
                )));
            }
            if Instant::now() >= deadline {
                return Err(mlua::Error::RuntimeError(format!(
                    "{CANCEL_PREFIX}{}",
                    CancelReason::DeadlineExceeded
                )));
            }
            let total = executed_hook.fetch_add(u64::from(hook_step), Ordering::Relaxed)
                + u64::from(hook_step);
            if total > max_instructions {
                return Err(mlua::Error::RuntimeError(format!(
                    "{LIMIT_PREFIX}Lua workflow exceeded instruction budget ({max_instructions} instructions)"
                )));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|e| map_lua_error(&e, &core))?;

    let prepared_source = desugar_lua54_goto_method(source);
    let chunk_name = format!("@{}", config.script_name);
    let eval_res = lua
        .load(&prepared_source)
        .set_name(&chunk_name)
        .set_mode(ChunkMode::Text)
        .eval::<Value>();

    lua.remove_hook();

    let returned_value = eval_res.map_err(|err| map_lua_error(&err, &core))?;
    let json_val = lua_value_to_json(&lua, returned_value)?;
    let trace_bundle = core.trace.borrow().build_bundle();
    let logs = core.logs.borrow().clone();

    Ok(LuaWorkflowResult {
        value: json_val,
        logs,
        trace: trace_bundle,
        elapsed_ms: core.elapsed_ms(),
        instructions_estimate: executed.load(Ordering::Relaxed),
    })
}

fn install_omasium_api(lua: &Lua, core: Rc<RuntimeCore>) -> mlua::Result<()> {
    let api = lua.create_table()?;

    // omasium.tab("current" | tab_id) -> LuaPage
    {
        let core = Rc::clone(&core);
        api.set(
            "tab",
            lua.create_function(move |lua, selector: Option<String>| {
                if let Err(err) = core.cancel.check() {
                    return Err(core.stash_error(err));
                }
                let raw = selector.unwrap_or_else(|| "current".to_owned());
                let resolved_id = if raw == "current" {
                    if let Some(bound) = &core.config.bound_tab_id {
                        bound.clone()
                    } else if core.authority.allow_current_tab_alias {
                        let backend = core.lock_backend()?;
                        backend.current_tab_id().ok_or_else(|| {
                            core.stash_error(AutomationError::UnknownTab("current".to_owned()))
                        })?
                    } else {
                        return Err(core.stash_error(AutomationError::PermissionDenied {
                            code: "focused_target_forbidden".to_owned(),
                            message: "external workflow sessions cannot inherit 'current' focus without explicit --tab binding".to_owned(),
                        }));
                    }
                } else {
                    raw
                };
                let _meta = core.resolve_tab_access(&resolved_id)?;
                lua.create_userdata(LuaPage {
                    tab_id: resolved_id,
                    core: Rc::clone(&core),
                })
            })?,
        )?;
    }

    // omasium.open(url) -> LuaPage
    {
        let core = Rc::clone(&core);
        api.set(
            "open",
            lua.create_function(move |lua, url: String| {
                if let Err(err) = core.cancel.check() {
                    return Err(core.stash_error(err));
                }
                if let Err(err) = core.authority.check_act(false) {
                    return Err(core.stash_error(err));
                }
                let t0 = Instant::now();
                let tab_id = {
                    let mut backend = core.lock_backend()?;
                    backend.open_tab(&url).map_err(|e| core.stash_error(e))?
                };
                core.trace.borrow_mut().record_action(
                    &tab_id,
                    "open",
                    Some(url),
                    None,
                    None,
                    core.elapsed_ms(),
                    u64::try_from(t0.elapsed().as_millis()).unwrap_or(0),
                    Ok(()),
                );
                lua.create_userdata(LuaPage {
                    tab_id,
                    core: Rc::clone(&core),
                })
            })?,
        )?;
    }

    // omasium.call(action_id, params?) -> decoded JSON table
    {
        let core = Rc::clone(&core);
        api.set(
            "call",
            lua.create_function(
                move |lua, (action_id_str, params): (String, Option<Value>)| {
                    if let Err(err) = core.cancel.check() {
                        return Err(core.stash_error(err));
                    }
                    if let Err(err) = core.authority.check_action_namespace(&action_id_str) {
                        return Err(core.stash_error(err));
                    }

                    let action_id = ActionId::try_new(&action_id_str).map_err(|e| {
                        core.stash_error(AutomationError::Unsupported(format!(
                            "invalid action ID '{action_id_str}': {e}"
                        )))
                    })?;

                    let params_json = match params {
                        Some(v) if !matches!(v, Value::Nil) => {
                            lua_value_to_json(lua, v).map_err(|e| core.stash_error(e))?
                        }
                        _ => json!({}),
                    };

                    let (target, args) = split_target_and_args(&params_json);
                    let req_id = {
                        let mut seq = core.next_req_id.borrow_mut();
                        *seq += 1;
                        format!("lua_req_{}", *seq)
                    };
                    let req = ActionRequest::new(req_id, action_id)
                        .with_target(target)
                        .with_args(args);

                    let Some(broker_arc) = &core.broker else {
                        return Err(core.stash_error(AutomationError::Unsupported(
                            "no broker attached to Lua workflow session".to_owned(),
                        )));
                    };

                    let t0 = Instant::now();
                    let resp = {
                        let mut broker = broker_arc.lock().map_err(|_| {
                            core.stash_error(AutomationError::Io(
                                "broker mutex poisoned".to_owned(),
                            ))
                        })?;
                        broker.dispatch_action(&core.authority.caller, &req)
                    };

                    let outcome = action_response_to_result(resp);
                    core.trace.borrow_mut().record_action(
                        req.target.tab_id.as_deref().unwrap_or("browser"),
                        format!("call:{action_id_str}"),
                        None,
                        None,
                        None,
                        core.elapsed_ms(),
                        u64::try_from(t0.elapsed().as_millis()).unwrap_or(0),
                        outcome.as_ref().map(|_| ()),
                    );
                    let result_json = outcome.map_err(|e| core.stash_error(e))?;
                    lua.to_value(&result_json)
                },
            )?,
        )?;
    }

    // omasium.workflow_registry(dir) -> list of { id = "user.<name>", name, path, summary }
    {
        let core = Rc::clone(&core);
        api.set(
            "workflow_registry",
            lua.create_function(move |lua, dir: String| {
                if let Err(err) = core.cancel.check() {
                    return Err(core.stash_error(err));
                }
                let entries =
                    discover_workflows(Path::new(&dir)).map_err(|e| core.stash_error(e))?;
                let list = lua.create_table()?;
                for (i, entry) in entries.into_iter().enumerate() {
                    let item = lua.create_table()?;
                    item.set("id", entry.id)?;
                    item.set("name", entry.name)?;
                    item.set("path", entry.path.to_string_lossy().as_ref())?;
                    item.set("summary", entry.summary)?;
                    list.set(i + 1, item)?;
                }
                Ok(list)
            })?,
        )?;
    }

    // omasium.is_cancelled() -> bool
    {
        let core = Rc::clone(&core);
        api.set(
            "is_cancelled",
            lua.create_function(move |_, ()| Ok(core.cancel.is_cancelled()))?,
        )?;
    }

    // Read-only proxy protecting `omasium` global from mutation.
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", api)?;
    meta.set(
        "__newindex",
        lua.create_function(
            |_, (_tbl, key, _val): (Table, Value, Value)| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError(format!(
                    "{SANDBOX_PREFIX}cannot mutate read-only global `omasium.{}`",
                    key.to_string().unwrap_or_else(|_| "?".to_owned())
                )))
            },
        )?,
    )?;
    meta.set("__metatable", false)?;
    proxy.set_metatable(Some(meta))?;
    lua.globals().set("omasium", proxy)?;
    Ok(())
}

// -----------------------------------------------------------------------------
// LuaPage UserData
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct LuaPage {
    tab_id: String,
    core: Rc<RuntimeCore>,
}

impl UserData for LuaPage {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("tab_id", |_, this, ()| Ok(this.tab_id.clone()));

        methods.add_method("url", |_, this, ()| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            Ok(meta.url)
        });

        methods.add_method("title", |_, this, ()| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            Ok(meta.title)
        });

        methods.add_method("document_revision", |_, this, ()| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            Ok(meta.document_revision)
        });

        methods.add_method("goto", |lua, this, (url, opts): (String, Option<Table>)| {
            page_goto_impl(lua, this, url, opts)
        });

        methods.add_method(
            "navigate",
            |lua, this, (url, opts): (String, Option<Table>)| page_goto_impl(lua, this, url, opts),
        );

        methods.add_method("snapshot", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let (offset, limit, selector) = match opts {
                Some(t) => (
                    t.get::<Option<usize>>("offset")?.unwrap_or(0),
                    t.get::<Option<usize>>("limit")?.unwrap_or(240),
                    t.get::<Option<String>>("selector")?,
                ),
                None => (0, 240, None),
            };
            if !(1..=500).contains(&limit)
                || selector
                    .as_ref()
                    .is_some_and(|s| s.trim().is_empty() || s.len() > 4096)
            {
                return Err(mlua::Error::RuntimeError(
                    "Use a limit of 1 to 500 and a nonempty CSS root if specified".into(),
                ));
            }
            let (snap, total) = {
                let mut backend = this.core.lock_backend()?;
                backend
                    .snapshot_page(&this.tab_id, offset, limit, selector.as_deref())
                    .map_err(|e| this.core.stash_error(e))?
            };
            let (text, next) = snap.paged_text(offset, total);
            let tbl = lua.create_table()?;
            tbl.set("tab_id", snap.tab_id)?;
            tbl.set("url", snap.url)?;
            tbl.set("title", snap.title)?;
            tbl.set("document_revision", snap.document_revision)?;
            tbl.set("text", text)?;
            tbl.set("node_count", snap.nodes.len())?;
            tbl.set("total_nodes", total)?;
            tbl.set("offset", offset)?;
            tbl.set("limit", limit)?;
            tbl.set("next_offset", next)?;
            tbl.set("has_more", next.is_some())?;
            tbl.set("truncated", next.is_some())?;
            tbl.set("truncation_reason", next.map(|_| "node_limit"))?;
            let nodes_tbl = lua.create_table()?;
            for (idx, n) in snap.nodes.iter().enumerate() {
                let Value::Table(nt) = lua.to_value(n)? else {
                    return Err(mlua::Error::RuntimeError("Invalid snapshot node".into()));
                };
                nt.set("ref", n.ref_id.clone())?;
                nodes_tbl.set(idx + 1, nt)?;
            }
            tbl.set("nodes", nodes_tbl)?;
            Ok(tbl)
        });

        methods.add_method("read_markdown", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let html = {
                let backend = this.core.lock_backend()?;
                backend
                    .page_html(&this.tab_id)
                    .map_err(|e| this.core.stash_error(e))?
            };
            let mode = match opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("mode").ok().flatten())
                .as_deref()
            {
                Some("full") => ExtractMode::Full,
                _ => ExtractMode::Article,
            };
            let header = match opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("header").ok().flatten())
                .as_deref()
            {
                Some("yaml_frontmatter") | Some("frontmatter") => HeaderFormat::Frontmatter,
                Some("source_header") | Some("title_only") => HeaderFormat::SourceHeader,
                _ => HeaderFormat::None,
            };
            let extract_opts = ExtractOptions {
                mode,
                header,
                base_url: Some(meta.url.clone()),
                ..ExtractOptions::default()
            };
            let extracted = extract_html(&html, &extract_opts).map_err(|e| {
                this.core
                    .stash_error(AutomationError::Extract(e.to_string()))
            })?;

            let payload = json!({
                "markdown": extracted.markdown,
                "title": extracted.document.metadata.title,
                "url": meta.url,
                "word_count": extracted.report.word_count,
                "reading_time_min": extracted.report.reading_time_min,
                "mode": extracted.report.mode,
                "adapter": extracted.report.adapter,
                "confidence": extracted.report.confidence,
                "stripped_nodes": extracted.report.stripped_nodes,
                "headings": extracted.report.headings,
            });
            lua.to_value(&payload)
        });

        methods.add_method("screenshot", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_capture(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let sc_opts = ScreenshotOptions {
                selector: opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("selector").ok().flatten()),
                full_page: opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<bool>>("full_page").ok().flatten())
                    .unwrap_or(false),
                path: opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("path").ok().flatten()),
                format: opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("format").ok().flatten())
                    .unwrap_or_else(|| "png".to_owned()),
            };
            let artifact = {
                let mut backend = this.core.lock_backend()?;
                backend
                    .capture_screenshot(&this.tab_id, &sc_opts)
                    .map_err(|e| this.core.stash_error(e))?
            };
            this.core.trace.borrow_mut().record_screenshot(
                &this.tab_id,
                &artifact,
                this.core.elapsed_ms(),
            );
            lua.to_value(&artifact)
        });

        // Locator constructors on page
        methods.add_method("locator", |lua, this, expr: String| {
            let loc = Locator::parse(&expr).map_err(|e| this.core.stash_error(e))?;
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: loc,
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method(
            "get_by_role",
            |lua, this, (role, opts): (String, Option<Table>)| {
                let role_opts = parse_role_opts(opts.as_ref())?;
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: Locator::from_role(role, role_opts),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_text",
            |lua, this, (text, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: Locator::from_text(text, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_label",
            |lua, this, (label, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: Locator::from_label(label, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_placeholder",
            |lua, this, (placeholder, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: Locator::from_placeholder(placeholder, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method("get_by_test_id", |lua, this, id: String| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: Locator::from_test_id(id),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("frame_locator", |lua, this, sel: String| {
            let fl = FrameLocator::parse(&sel).map_err(|e| this.core.stash_error(e))?;
            lua.create_userdata(LuaFrameLocator {
                tab_id: this.tab_id.clone(),
                frame_locator: fl,
                core: Rc::clone(&this.core),
            })
        });

        // Race-free compound waiters (arm subscription BEFORE calling Lua trigger closure!)
        methods.add_method(
            "expect_download",
            |lua, this, (trigger, opts): (Function, Option<Table>)| {
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let dl = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    "expect_download",
                    &wait_opts,
                    trigger,
                    |evt| match evt {
                        PageEvent::Download(d) => Some(d),
                        _ => None,
                    },
                )?;
                lua.to_value(&dl)
            },
        );

        methods.add_method(
            "expect_popup",
            |lua, this, (trigger, opts): (Function, Option<Table>)| {
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let pop = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    "expect_popup",
                    &wait_opts,
                    trigger,
                    |evt| match evt {
                        PageEvent::Popup(p) => Some(p),
                        _ => None,
                    },
                )?;
                let _meta = this.core.resolve_tab_access(&pop.popup_tab_id)?;
                lua.create_userdata(LuaPage {
                    tab_id: pop.popup_tab_id,
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "expect_response",
            |lua, this, (glob, trigger, opts): (String, Function, Option<Table>)| {
                let pattern = UrlPattern::parse(&glob).map_err(|e| this.core.stash_error(e))?;
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let resp = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    &format!("expect_response({glob})"),
                    &wait_opts,
                    trigger,
                    move |evt| match evt {
                        PageEvent::Response(r) if pattern.matches(&r.url) => Some(r),
                        _ => None,
                    },
                )?;
                lua.to_value(&resp)
            },
        );

        methods.add_method(
            "expect_navigation",
            |lua, this, (glob, trigger, opts): (String, Function, Option<Table>)| {
                let pattern = UrlPattern::parse(&glob).map_err(|e| this.core.stash_error(e))?;
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let nav = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    &format!("expect_navigation({glob})"),
                    &wait_opts,
                    trigger,
                    move |evt| match evt {
                        PageEvent::Navigation(n) if pattern.matches(&n.url) => Some(n),
                        _ => None,
                    },
                )?;
                lua.to_value(&nav)
            },
        );

        methods.add_method(
            "expect_console",
            |lua, this, (trigger, opts): (Function, Option<Table>)| {
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let level_filter = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("level").ok().flatten());
                let msg = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    "expect_console",
                    &wait_opts,
                    trigger,
                    move |evt| match evt {
                        PageEvent::Console(c)
                            if level_filter
                                .as_deref()
                                .is_none_or(|l| c.level.eq_ignore_ascii_case(l)) =>
                        {
                            Some(c)
                        }
                        _ => None,
                    },
                )?;
                lua.to_value(&msg)
            },
        );

        methods.add_method(
            "expect_dialog",
            |lua, this, (trigger, opts): (Function, Option<Table>)| {
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let dlg = run_lua_armed_wait(
                    lua,
                    &this.core,
                    &this.tab_id,
                    "expect_dialog",
                    &wait_opts,
                    trigger,
                    |evt| match evt {
                        PageEvent::Dialog(d) => Some(d),
                        _ => None,
                    },
                )?;
                lua.to_value(&dlg)
            },
        );

        methods.add_method(
            "wait_for_url",
            |_, this, (glob, opts): (String, Option<Table>)| {
                let meta = this.core.resolve_tab_access(&this.tab_id)?;
                this.core
                    .authority
                    .check_look(meta.is_private)
                    .map_err(|e| this.core.stash_error(e))?;
                let pattern = UrlPattern::parse(&glob).map_err(|e| this.core.stash_error(e))?;
                let wait_opts = parse_wait_opts(&this.core, opts.as_ref());
                let mut backend = this.core.lock_backend()?;
                wait_for_url(
                    &mut *backend,
                    &this.tab_id,
                    &pattern,
                    &wait_opts,
                    &this.core.cancel,
                )
                .map_err(|e| this.core.stash_error(e))
            },
        );

        // Network interception: page:route(glob, handler)
        methods.add_method("route", |lua, this, (glob, handler): (String, Function)| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let pattern = UrlPattern::parse(&glob).map_err(|e| this.core.stash_error(e))?;
            let route_id = {
                let mut backend = this.core.lock_backend()?;
                backend
                    .add_route(&this.tab_id, pattern, RouteHandler::HostManaged)
                    .map_err(|e| this.core.stash_error(e))?
            };
            let key = lua.create_registry_value(handler)?;
            this.core.lua_routes.borrow_mut().insert(route_id, key);
            Ok(route_id.0)
        });

        methods.add_method("unroute", |_, this, route_id: u64| {
            let id = RouteId(route_id);
            this.core.lua_routes.borrow_mut().remove(&id);
            let mut backend = this.core.lock_backend()?;
            Ok(backend.remove_route(&this.tab_id, id))
        });

        // Dispatch a network fetch through registered routes (convenient for Lua route tests/workflows).
        methods.add_method(
            "fetch",
            |lua, this, (url, opts): (String, Option<Table>)| {
                let meta = this.core.resolve_tab_access(&this.tab_id)?;
                this.core
                    .authority
                    .check_act(meta.is_private)
                    .map_err(|e| this.core.stash_error(e))?;
                let method = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("method").ok().flatten())
                    .unwrap_or_else(|| "GET".to_owned());
                let headers = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<Table>>("headers").ok().flatten())
                    .map(|h| lua_table_to_string_map(&h))
                    .transpose()?
                    .unwrap_or_default();
                let post_data = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<String>>("body").ok().flatten())
                    .map(String::into_bytes);

                let req = NetworkRequest {
                    request_id: String::new(),
                    method,
                    url,
                    headers,
                    post_data,
                    resource_type: "fetch".to_owned(),
                    frame_id: "main".to_owned(),
                    timestamp_ms: this.core.elapsed_ms(),
                };

                // Arm response subscription before dispatching so host-managed route response is returned directly.
                let sub = {
                    let mut backend = this.core.lock_backend()?;
                    backend
                        .subscribe_events(&this.tab_id)
                        .map_err(|e| this.core.stash_error(e))?
                };
                let immediate = {
                    let mut backend = this.core.lock_backend()?;
                    backend
                        .dispatch_network_request(&this.tab_id, req.clone())
                        .map_err(|e| this.core.stash_error(e))?
                };
                this.core.flush_lua_routes(lua, &this.tab_id)?;
                let events = {
                    let mut backend = this.core.lock_backend()?;
                    let evts = backend.poll_events(&this.tab_id, sub);
                    backend.unsubscribe_events(&this.tab_id, sub);
                    evts
                };

                if let Some(resp) = immediate {
                    this.core
                        .trace
                        .borrow_mut()
                        .record_network(&this.tab_id, &req, &resp, None);
                    return lua.to_value(&json!({
                        "request_id": resp.request_id,
                        "url": resp.url,
                        "status": resp.status,
                        "headers": resp.headers,
                        "body": resp.body_text(),
                        "from_route": resp.from_route,
                        "aborted_reason": resp.aborted_reason,
                    }));
                }

                for evt in events {
                    if let PageEvent::Response(r) = evt {
                        return lua.to_value(&r);
                    }
                }
                Ok(Value::Nil)
            },
        );

        // Strictly gated dev-profile-only page:eval(js).
        methods.add_method("eval", |lua, this, script: String| {
            if let Err(err) = this.core.cancel.check() {
                return Err(this.core.stash_error(err));
            }
            let meta = {
                let backend = this.core.lock_backend()?;
                backend
                    .tab_meta(&this.tab_id)
                    .map_err(|e| this.core.stash_error(e))?
            };
            if let Err(err) = this.core.authority.check_dev_eval(
                &meta.profile_name,
                meta.is_private,
                meta.is_disposable_dev_profile,
            ) {
                return Err(this.core.stash_error(err));
            }
            let t0 = Instant::now();
            let val = {
                let mut backend = this.core.lock_backend()?;
                backend
                    .eval_js(&this.tab_id, &script)
                    .map_err(|e| this.core.stash_error(e))?
            };
            this.core.trace.borrow_mut().record_action(
                &this.tab_id,
                "eval",
                None,
                Some("main".to_owned()),
                Some(meta.document_revision),
                this.core.elapsed_ms(),
                u64::try_from(t0.elapsed().as_millis()).unwrap_or(0),
                Ok(()),
            );
            lua.to_value(&val)
        });
    }
}

/// Race-free Lua compound wait helper:
/// 1. Arms `ArmedWait` on `backend` BEFORE running Lua `trigger()`.
/// 2. Releases the backend mutex and invokes `trigger()`.
/// 3. Flushes any host-managed Lua route callbacks triggered inside `trigger()`.
/// 4. Polls/awaits the matching event, checking `CancelToken` and flushing routes each tick.
fn run_lua_armed_wait<R, F>(
    lua: &Lua,
    core: &Rc<RuntimeCore>,
    tab_id: &str,
    operation: &str,
    opts: &WaitOptions,
    trigger: Function,
    mut extract: F,
) -> mlua::Result<R>
where
    F: FnMut(PageEvent) -> Option<R>,
{
    let meta = core.resolve_tab_access(tab_id)?;
    core.authority
        .check_look(meta.is_private)
        .map_err(|e| core.stash_error(e))?;

    // Step 1: Arm subscription BEFORE executing the trigger function!
    let armed = {
        let mut backend = core.lock_backend()?;
        ArmedWait::arm(&mut *backend, tab_id, operation, &core.cancel)
            .map_err(|e| core.stash_error(e))?
    };

    // Step 2: Run the trigger closure with backend mutex UNLOCKED so Lua can interact freely.
    if let Err(err) = trigger.call::<Value>(()) {
        if let Ok(mut backend) = core.lock_backend() {
            armed.disarm(&mut *backend);
        }
        return Err(err);
    }

    // Step 3: Flush any Lua route handlers queued synchronously by the trigger.
    if let Err(err) = core.flush_lua_routes(lua, tab_id) {
        if let Ok(mut backend) = core.lock_backend() {
            armed.disarm(&mut *backend);
        }
        return Err(err);
    }

    // Step 4: Poll immediately (0-latency catch for synchronous events), then loop until deadline.
    let start = Instant::now();
    let deadline = start + Duration::from_millis(opts.timeout_ms);
    loop {
        if let Err(err) = core.cancel.check() {
            if let Ok(mut backend) = core.lock_backend() {
                armed.disarm(&mut *backend);
            }
            return Err(core.stash_error(err));
        }

        core.flush_lua_routes(lua, tab_id)?;

        let matched = {
            let mut backend = core.lock_backend()?;
            armed.try_poll_match(&mut *backend, &mut extract)
        };
        match matched {
            Ok(None) => {}
            result => {
                if let Ok(mut backend) = core.lock_backend() {
                    armed.disarm(&mut *backend);
                }
                return result
                    .map(|value| value.expect("matched event"))
                    .map_err(|e| core.stash_error(e));
            }
        }

        if Instant::now() >= deadline {
            if let Ok(mut backend) = core.lock_backend() {
                armed.disarm(&mut *backend);
            }
            return Err(core.stash_error(AutomationError::Timeout {
                operation: operation.to_owned(),
                failing_check: None,
                elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                last_reason: "expected event did not arrive before deadline".to_owned(),
            }));
        }

        {
            let mut backend = core.lock_backend()?;
            backend.advance_frame(tab_id);
        }
        if opts.poll_interval_ms > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_dur = remaining.min(Duration::from_millis(opts.poll_interval_ms));
            if !sleep_dur.is_zero() {
                std::thread::sleep(sleep_dur);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// LuaFrameLocator UserData
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct LuaFrameLocator {
    tab_id: String,
    frame_locator: FrameLocator,
    core: Rc<RuntimeCore>,
}

impl UserData for LuaFrameLocator {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("frame_locator", |lua, this, sel: String| {
            let nested = this
                .frame_locator
                .frame_locator(&sel)
                .map_err(|e| this.core.stash_error(e))?;
            lua.create_userdata(LuaFrameLocator {
                tab_id: this.tab_id.clone(),
                frame_locator: nested,
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("locator", |lua, this, expr: String| {
            let loc = this
                .frame_locator
                .locator(&expr)
                .map_err(|e| this.core.stash_error(e))?;
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: loc,
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method(
            "get_by_role",
            |lua, this, (role, opts): (String, Option<Table>)| {
                let role_opts = parse_role_opts(opts.as_ref())?;
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this.frame_locator.get_by_role(role, role_opts),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_text",
            |lua, this, (text, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this.frame_locator.get_by_text(text, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_label",
            |lua, this, (label, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this.frame_locator.get_by_label(label, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_placeholder",
            |lua, this, (ph, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this.frame_locator.get_by_placeholder(ph, exact),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method("get_by_test_id", |lua, this, id: String| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.frame_locator.get_by_test_id(id),
                core: Rc::clone(&this.core),
            })
        });
    }
}

// -----------------------------------------------------------------------------
// LuaLocator UserData
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct LuaLocator {
    tab_id: String,
    locator: Locator,
    core: Rc<RuntimeCore>,
}

impl UserData for LuaLocator {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(this.locator.to_string())
        });

        methods.add_method("locator", |lua, this, expr: String| {
            let chained = this
                .locator
                .locator(&expr)
                .map_err(|e| this.core.stash_error(e))?;
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: chained,
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method(
            "get_by_role",
            |lua, this, (role, opts): (String, Option<Table>)| {
                let role_opts = parse_role_opts(opts.as_ref())?;
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this
                        .locator
                        .clone()
                        .chain(Locator::from_role(role, role_opts)),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_text",
            |lua, this, (text, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this.locator.clone().chain(Locator::from_text(text, exact)),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_label",
            |lua, this, (label, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this
                        .locator
                        .clone()
                        .chain(Locator::from_label(label, exact)),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method(
            "get_by_placeholder",
            |lua, this, (ph, opts): (String, Option<Table>)| {
                let exact = parse_exact_opt(opts.as_ref());
                lua.create_userdata(LuaLocator {
                    tab_id: this.tab_id.clone(),
                    locator: this
                        .locator
                        .clone()
                        .chain(Locator::from_placeholder(ph, exact)),
                    core: Rc::clone(&this.core),
                })
            },
        );

        methods.add_method("get_by_test_id", |lua, this, id: String| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.locator.clone().chain(Locator::from_test_id(id)),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("filter", |lua, this, opts: Table| {
            let filter = parse_locator_filter(&opts)?;
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.locator.clone().filter(filter),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("nth", |lua, this, index: isize| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.locator.clone().nth(index),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("first", |lua, this, ()| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.locator.clone().first(),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("last", |lua, this, ()| {
            lua.create_userdata(LuaLocator {
                tab_id: this.tab_id.clone(),
                locator: this.locator.clone().last(),
                core: Rc::clone(&this.core),
            })
        });

        methods.add_method("click", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::click(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "click",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method("fill", |lua, this, (val, opts): (String, Option<Table>)| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::fill(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    &val,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "fill",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method("type", |lua, this, (val, opts): (String, Option<Table>)| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::type_text(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    &val,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "type",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method(
            "press",
            |lua, this, (key, opts): (String, Option<Table>)| {
                let meta = this.core.resolve_tab_access(&this.tab_id)?;
                this.core
                    .authority
                    .check_act(meta.is_private)
                    .map_err(|e| this.core.stash_error(e))?;
                let act_opts = parse_action_opts(&this.core, opts.as_ref());
                let t0 = Instant::now();
                let outcome = {
                    let mut backend = this.core.lock_backend()?;
                    ActionabilityEngine::press(
                        &mut *backend,
                        &this.tab_id,
                        &this.locator,
                        &key,
                        &act_opts,
                        &this.core.cancel,
                    )
                };
                record_locator_action(
                    &this.core,
                    &this.tab_id,
                    "press",
                    &this.locator,
                    t0,
                    &outcome,
                );
                let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
                this.core.flush_lua_routes(lua, &this.tab_id)?;
                Ok(())
            },
        );

        methods.add_method("check", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::set_checked(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    true,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "check",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method("uncheck", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::set_checked(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    false,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "uncheck",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method("hover", |lua, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_act(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let t0 = Instant::now();
            let outcome = {
                let mut backend = this.core.lock_backend()?;
                ActionabilityEngine::hover(
                    &mut *backend,
                    &this.tab_id,
                    &this.locator,
                    &act_opts,
                    &this.core.cancel,
                )
            };
            record_locator_action(
                &this.core,
                &this.tab_id,
                "hover",
                &this.locator,
                t0,
                &outcome,
            );
            let _ok = outcome.map_err(|e| this.core.stash_error(e))?;
            this.core.flush_lua_routes(lua, &this.tab_id)?;
            Ok(())
        });

        methods.add_method("text_content", |_, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let mut backend = this.core.lock_backend()?;
            ActionabilityEngine::text_content(
                &mut *backend,
                &this.tab_id,
                &this.locator,
                &act_opts,
                &this.core.cancel,
            )
            .map_err(|e| this.core.stash_error(e))
        });

        methods.add_method("wait_for", |_, this, opts: Option<Table>| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let state = match opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("state").ok().flatten())
            {
                Some(raw) => WaitState::parse(&raw).map_err(|e| this.core.stash_error(e))?,
                None => WaitState::Visible,
            };
            let act_opts = parse_action_opts(&this.core, opts.as_ref());
            let mut backend = this.core.lock_backend()?;
            ActionabilityEngine::wait_for_state(
                &mut *backend,
                &this.tab_id,
                &this.locator,
                state,
                &act_opts,
                &this.core.cancel,
            )
            .map_err(|e| this.core.stash_error(e))
        });

        methods.add_method("count", |_, this, ()| {
            let meta = this.core.resolve_tab_access(&this.tab_id)?;
            this.core
                .authority
                .check_look(meta.is_private)
                .map_err(|e| this.core.stash_error(e))?;
            let mut backend = this.core.lock_backend()?;
            let probes = backend
                .resolve_locator(&this.tab_id, &this.locator)
                .map_err(|e| this.core.stash_error(e))?;
            Ok(probes.len())
        });
    }
}

// -----------------------------------------------------------------------------
// LuaRouteHandle UserData (passed into `page:route(glob, handler)`)
// -----------------------------------------------------------------------------

struct LuaRouteHandle {
    request: NetworkRequest,
    decision: Rc<RefCell<Option<RouteAction>>>,
}

impl UserData for LuaRouteHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("request", |lua, this, ()| {
            network_request_to_lua(lua, &this.request)
        });

        methods.add_method("fulfill", |_, this, opts: Table| {
            let status = opts.get::<Option<u16>>("status")?.unwrap_or(200);
            let content_type = opts.get::<Option<String>>("content_type")?;
            let headers = opts
                .get::<Option<Table>>("headers")?
                .map(|h| lua_table_to_string_map(&h))
                .transpose()?
                .unwrap_or_default();
            let body = opts
                .get::<Option<String>>("body")?
                .unwrap_or_default()
                .into_bytes();
            *this.decision.borrow_mut() = Some(RouteAction::Fulfill {
                status,
                headers,
                body,
                content_type,
            });
            Ok(())
        });

        methods.add_method("abort", |_, this, reason: Option<String>| {
            let r = reason
                .as_deref()
                .map(AbortReason::from_name)
                .unwrap_or(AbortReason::Failed);
            *this.decision.borrow_mut() = Some(RouteAction::Abort { reason: r });
            Ok(())
        });

        methods.add_method("continue", |_, this, opts: Option<Table>| {
            let override_url = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("url").ok().flatten());
            let override_method = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("method").ok().flatten());
            let override_headers = opts
                .as_ref()
                .and_then(|t| t.get::<Option<Table>>("headers").ok().flatten())
                .map(|h| lua_table_to_string_map(&h))
                .transpose()?
                .unwrap_or_default();
            let override_post_data = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("post_data").ok().flatten())
                .map(String::into_bytes);
            *this.decision.borrow_mut() = Some(RouteAction::Continue {
                override_url,
                override_method,
                override_headers,
                override_post_data,
            });
            Ok(())
        });
    }
}

// -----------------------------------------------------------------------------
// Lua Option Parsing, Conversions & Error Mapping
// -----------------------------------------------------------------------------

fn record_locator_action(
    core: &RuntimeCore,
    tab_id: &str,
    kind: &str,
    locator: &Locator,
    t0: Instant,
    outcome: &Result<crate::actionability::ActionabilityOutcome, AutomationError>,
) {
    let dur = u64::try_from(t0.elapsed().as_millis()).unwrap_or(0);
    match outcome {
        Ok(ok) => core.trace.borrow_mut().record_action(
            tab_id,
            kind,
            Some(locator.to_string()),
            Some(ok.target.frame_id.clone()),
            Some(ok.target.document_revision),
            core.elapsed_ms(),
            dur,
            Ok(()),
        ),
        Err(err) => core.trace.borrow_mut().record_action(
            tab_id,
            kind,
            Some(locator.to_string()),
            None,
            None,
            core.elapsed_ms(),
            dur,
            Err(err),
        ),
    }
}

fn parse_role_opts(opts: Option<&Table>) -> mlua::Result<RoleOptions> {
    let Some(tbl) = opts else {
        return Ok(RoleOptions::default());
    };
    Ok(RoleOptions {
        name: tbl.get::<Option<String>>("name")?,
        exact: tbl.get::<Option<bool>>("exact")?.unwrap_or(false),
        checked: tbl.get::<Option<bool>>("checked")?,
        disabled: tbl.get::<Option<bool>>("disabled")?,
        pressed: tbl.get::<Option<bool>>("pressed")?,
        expanded: tbl.get::<Option<bool>>("expanded")?,
        level: tbl.get::<Option<u8>>("level")?,
    })
}

fn parse_exact_opt(opts: Option<&Table>) -> bool {
    opts.and_then(|t| t.get::<Option<bool>>("exact").ok().flatten())
        .unwrap_or(false)
}

fn parse_action_opts(core: &RuntimeCore, opts: Option<&Table>) -> ActionOptions {
    let mut out = core.default_action_opts();
    if let Some(tbl) = opts {
        if let Ok(Some(t)) = tbl.get::<Option<u64>>("timeout") {
            out.timeout_ms = t;
        } else if let Ok(Some(t)) = tbl.get::<Option<u64>>("timeout_ms") {
            out.timeout_ms = t;
        }
        if let Ok(Some(f)) = tbl.get::<Option<bool>>("force") {
            out.force = f;
        }
        if let Ok(Some(tr)) = tbl.get::<Option<bool>>("trial") {
            out.trial = tr;
        }
    }
    out
}

fn parse_wait_opts(core: &RuntimeCore, opts: Option<&Table>) -> WaitOptions {
    let mut out = core.default_wait_opts();
    if let Some(tbl) = opts {
        if let Ok(Some(t)) = tbl.get::<Option<u64>>("timeout") {
            out.timeout_ms = t;
        } else if let Ok(Some(t)) = tbl.get::<Option<u64>>("timeout_ms") {
            out.timeout_ms = t;
        }
    }
    out
}

fn parse_locator_filter(opts: &Table) -> mlua::Result<LocatorFilter> {
    let has_text = opts
        .get::<Option<String>>("has_text")?
        .map(TextMatcher::Contains);
    let has_not_text = opts
        .get::<Option<String>>("has_not_text")?
        .map(TextMatcher::Contains);

    let extract_loc = |key: &str, alias: &str| -> mlua::Result<Option<Box<Locator>>> {
        let val = match opts.get::<Value>(key)? {
            Value::Nil => opts.get::<Value>(alias)?,
            other => other,
        };
        match val {
            Value::Nil => Ok(None),
            Value::UserData(ud) => {
                let loc = ud.borrow::<LuaLocator>()?;
                Ok(Some(Box::new(loc.locator.clone())))
            }
            Value::String(s) => {
                let parsed = Locator::parse(&s.to_string_lossy())
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(Some(Box::new(parsed)))
            }
            other => Err(mlua::Error::RuntimeError(format!(
                "filter `{key}` expects a Locator or selector string, got {}",
                other.type_name()
            ))),
        }
    };

    let has_locator = extract_loc("has_locator", "has")?;
    let has_not_locator = extract_loc("has_not_locator", "has_not")?;

    Ok(LocatorFilter {
        has_text,
        has_not_text,
        has_locator,
        has_not_locator,
    })
}

fn parse_route_action_table(tbl: &Table) -> mlua::Result<RouteAction> {
    let action = tbl
        .get::<Option<String>>("action")?
        .unwrap_or_else(|| "continue".to_owned());
    match action.to_ascii_lowercase().as_str() {
        "fulfill" => {
            let status = tbl.get::<Option<u16>>("status")?.unwrap_or(200);
            let content_type = tbl.get::<Option<String>>("content_type")?;
            let headers = tbl
                .get::<Option<Table>>("headers")?
                .map(|h| lua_table_to_string_map(&h))
                .transpose()?
                .unwrap_or_default();
            let body = tbl
                .get::<Option<String>>("body")?
                .unwrap_or_default()
                .into_bytes();
            Ok(RouteAction::Fulfill {
                status,
                headers,
                body,
                content_type,
            })
        }
        "abort" => {
            let reason = tbl
                .get::<Option<String>>("reason")?
                .as_deref()
                .map(AbortReason::from_name)
                .unwrap_or(AbortReason::Failed);
            Ok(RouteAction::Abort { reason })
        }
        _ => {
            let override_url = tbl.get::<Option<String>>("url")?;
            let override_method = tbl.get::<Option<String>>("method")?;
            let override_headers = tbl
                .get::<Option<Table>>("headers")?
                .map(|h| lua_table_to_string_map(&h))
                .transpose()?
                .unwrap_or_default();
            let override_post_data = tbl
                .get::<Option<String>>("post_data")?
                .map(String::into_bytes);
            Ok(RouteAction::Continue {
                override_url,
                override_method,
                override_headers,
                override_post_data,
            })
        }
    }
}

fn network_request_to_lua(lua: &Lua, req: &NetworkRequest) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set("request_id", req.request_id.clone())?;
    tbl.set("method", req.method.clone())?;
    tbl.set("url", req.url.clone())?;
    tbl.set("resource_type", req.resource_type.clone())?;
    tbl.set("frame_id", req.frame_id.clone())?;
    let hdrs = lua.create_table()?;
    for (k, v) in &req.headers {
        hdrs.set(k.as_str(), v.as_str())?;
    }
    tbl.set("headers", hdrs)?;
    if let Some(pd) = &req.post_data {
        tbl.set("post_data", String::from_utf8_lossy(pd).as_ref())?;
    }
    Ok(tbl)
}

fn lua_table_to_string_map(tbl: &Table) -> mlua::Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for pair in tbl.pairs::<String, String>() {
        let (k, v) = pair?;
        map.insert(k, v);
    }
    Ok(map)
}

fn split_target_and_args(params: &JsonValue) -> (TargetRef, JsonValue) {
    let mut target = TargetRef::default();
    let Some(obj) = params.as_object() else {
        return (target, json!({}));
    };
    let mut args = obj.clone();
    if let Some(v) = obj.get("window_id").and_then(JsonValue::as_str) {
        target.window_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("tab_id").and_then(JsonValue::as_str) {
        target.tab_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("workspace_id").and_then(JsonValue::as_str) {
        target.workspace_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("profile_id").and_then(JsonValue::as_str) {
        target.profile_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("folder_id").and_then(JsonValue::as_str) {
        target.folder_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("pin_id").and_then(JsonValue::as_str) {
        target.pin_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("batch_id").and_then(JsonValue::as_str) {
        target.batch_id = Some(v.to_owned());
    }
    if let Some(v) = obj.get("host").and_then(JsonValue::as_str) {
        target.host = Some(v.to_owned());
    }
    if let Some(v) = obj.get("use_focused").and_then(JsonValue::as_bool) {
        target.use_focused = v;
        args.remove("use_focused");
    }
    (target, JsonValue::Object(args))
}

fn lua_value_to_json(lua: &Lua, val: Value) -> Result<JsonValue, AutomationError> {
    if matches!(val, Value::Nil) {
        return Ok(JsonValue::Null);
    }
    lua.from_value::<JsonValue>(val).map_err(|e| {
        AutomationError::Serialization(format!("failed converting Lua return value to JSON: {e}"))
    })
}

fn map_lua_error(err: &mlua::Error, core: &RuntimeCore) -> AutomationError {
    let raw = err.to_string();

    // 1. Recover exact typed AutomationError stashed by Rust callbacks.
    if let Some(stashed) = core.take_stashed_error(&raw) {
        return stashed;
    }

    // 2. Recover hook-triggered cancellation / takeover / revocation / deadline.
    if let Some(idx) = raw.find(CANCEL_PREFIX) {
        let rest = &raw[idx + CANCEL_PREFIX.len()..];
        let token = rest
            .split(|c: char| c.is_whitespace() || c == '\n' || c == ':')
            .next()
            .unwrap_or("");
        let reason = match token {
            "human_takeover" => CancelReason::HumanTakeover,
            "session_revoked" => CancelReason::SessionRevoked,
            "private_step" => CancelReason::PrivateStep,
            "deadline_exceeded" => CancelReason::DeadlineExceeded,
            _ => core.cancel.reason().unwrap_or(CancelReason::UserCancelled),
        };
        return AutomationError::Cancelled { reason };
    }

    // 3. Classify syntax, memory, instruction budget, and sandbox violations.
    match err {
        mlua::Error::SyntaxError { .. } => AutomationError::LuaSyntax(raw),
        mlua::Error::MemoryError(_) => {
            AutomationError::LuaResourceLimit(format!("Lua VM memory limit exceeded: {raw}"))
        }
        _ if raw.contains(LIMIT_PREFIX) => {
            AutomationError::LuaResourceLimit(raw.replace(LIMIT_PREFIX, ""))
        }
        _ if raw.contains(SANDBOX_PREFIX) || is_stripped_global_error(&raw) => {
            AutomationError::LuaSandboxViolation(raw.replace(SANDBOX_PREFIX, ""))
        }
        _ => AutomationError::LuaRuntime(raw),
    }
}

fn is_stripped_global_error(msg: &str) -> bool {
    [
        "global 'os'",
        "global 'io'",
        "global 'package'",
        "global 'debug'",
        "global 'dofile'",
        "global 'loadfile'",
        "global 'load'",
        "global 'require'",
    ]
    .iter()
    .any(|pat| msg.contains(pat))
}

fn page_goto_impl(
    lua: &Lua,
    page: &LuaPage,
    url: String,
    _opts: Option<Table>,
) -> mlua::Result<Value> {
    let meta = page.core.resolve_tab_access(&page.tab_id)?;
    page.core
        .authority
        .check_act(meta.is_private)
        .map_err(|e| page.core.stash_error(e))?;
    let t0 = Instant::now();
    let nav = {
        let mut backend = page.core.lock_backend()?;
        backend
            .goto(&page.tab_id, &url)
            .map_err(|e| page.core.stash_error(e))?
    };
    page.core.flush_lua_routes(lua, &page.tab_id)?;
    page.core.trace.borrow_mut().record_action(
        &page.tab_id,
        "goto",
        Some(url),
        Some("main".to_owned()),
        Some(nav.document_revision),
        page.core.elapsed_ms(),
        u64::try_from(t0.elapsed().as_millis()).unwrap_or(0),
        Ok(()),
    );
    lua.to_value(&nav)
}

/// Lua 5.4 treats `goto` as a reserved keyword, so `page:goto(url, opts)` is a
/// syntax error under raw Lua 5.4 even though `docs/cli.md` specifies the
/// Playwright-shaped `page:goto(...)` method name.
///
/// This lexical pass safely rewrites ONLY method-call syntax `<recv>:goto(<args>)`
/// outside strings and comments into `(function(__om_t) return __om_t["goto"](__om_t, <args>) end)(<recv>)`,
/// preserving line numbers, evaluating `<recv>` exactly once, and leaving real
/// `goto label` statements, `::label::` markers, strings, and comments untouched.
fn desugar_lua54_goto_method(src: &str) -> String {
    if src.as_bytes().first() == Some(&0x1b) || !src.contains("goto") {
        return src.to_owned();
    }
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 64);
    let mut i = 0usize;

    while i < len {
        // 1. Skip single/double-quoted strings verbatim.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let start = i;
            let q = bytes[i];
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // 2. Skip long bracket strings `[[...]]` / `[=[...]=]` verbatim.
        if bytes[i] == b'['
            && let Some(end) = scan_long_bracket(bytes, i)
        {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }

        // 3. Skip comments `--[[...]]` and `-- ...\n` verbatim.
        if bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            if i < len
                && bytes[i] == b'['
                && let Some(end) = scan_long_bracket(bytes, i)
            {
                i = end;
            } else {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // 4. Detect single `:` (not `::`) followed by `goto(` method invocation.
        if bytes[i] == b':'
            && (i == 0 || bytes[i - 1] != b':')
            && (i + 1 >= len || bytes[i + 1] != b':')
            && let Some((args_start, args_end)) = match_goto_call(bytes, i + 1)
        {
            let recv_start = find_receiver_start(out.as_bytes());
            if recv_start < out.len() {
                let recv = out.split_off(recv_start);
                let args_raw = &src[args_start..args_end];
                let args_desugared = desugar_lua54_goto_method(args_raw);
                if args_desugared.trim().is_empty() {
                    out.push_str(&format!("__omasium_goto({recv})"));
                } else {
                    out.push_str(&format!("__omasium_goto({recv}, {args_desugared})"));
                }
                i = args_end + 1;
                continue;
            }
        }

        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn scan_long_bracket(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() || bytes[start] != b'[' {
        return None;
    }
    let mut eq = 0usize;
    let mut j = start + 1;
    while j < bytes.len() && bytes[j] == b'=' {
        eq += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'[' {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b']' {
            let mut k = j + 1;
            let mut count = 0usize;
            while k < bytes.len() && bytes[k] == b'=' {
                count += 1;
                k += 1;
            }
            if count == eq && k < bytes.len() && bytes[k] == b']' {
                return Some(k + 1);
            }
        }
        j += 1;
    }
    Some(bytes.len())
}

fn match_goto_call(bytes: &[u8], mut i: usize) -> Option<(usize, usize)> {
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i + 4 > bytes.len() || &bytes[i..i + 4] != b"goto" {
        return None;
    }
    i += 4;
    if i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        return None;
    }
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return None;
    }
    let args_start = i + 1;
    let mut depth = 1usize;
    let mut j = args_start;
    while j < bytes.len() {
        match bytes[j] {
            b'"' | b'\'' => {
                let q = bytes[j];
                j += 1;
                while j < bytes.len() {
                    if bytes[j] == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == q {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((args_start, j));
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn find_receiver_start(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    let mut pos = end;
    loop {
        if pos == 0 {
            break;
        }
        let prev = bytes[pos - 1];
        if prev == b')' || prev == b']' {
            let open = if prev == b')' { b'(' } else { b'[' };
            let close = prev;
            let mut depth = 1usize;
            pos -= 1;
            while pos > 0 && depth > 0 {
                pos -= 1;
                if bytes[pos] == close {
                    depth += 1;
                } else if bytes[pos] == open {
                    depth -= 1;
                }
            }
            continue;
        }
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            while pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
                pos -= 1;
            }
            if pos > 0 && bytes[pos - 1] == b'.' {
                pos -= 1;
                continue;
            }
            break;
        }
        break;
    }
    pos
}

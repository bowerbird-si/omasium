//! Pure sandboxed Lua 5.4 evaluation host for Omasium configuration (`BWB-1487`).
//!
//! Security & determinism invariants (`docs/configuration.md`):
//! - Strips `os`, `io`, `package`, `debug`, `dofile`, `loadfile`, `load`, and `collectgarbage`.
//! - Enforces text-only chunk loading (`ChunkMode::Text`, rejecting Lua bytecode).
//! - Enforces bounded VM memory (`memory_limit_bytes`) and instruction budget (`max_instructions`).
//! - Installs a restricted `require(modname)` that resolves local `.lua` helpers
//!   strictly inside the user's canonicalized Omasium config directory — never
//!   discovering files in the current repository, working directory, or via symlink escape.
//! - Exposes a read-only `omasium` global table (`host`, `config_dir`, `version`).

use crate::diagnostics::{ConfigDiagnostic, DiagnosticKind};
use mlua::chunk::ChunkMode;
use mlua::{HookTriggers, Lua, LuaOptions, RegistryKey, StdLib, Table, Value, VmState};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Resource limits for sandboxed Lua configuration evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandboxLimits {
    /// Maximum Lua VM heap allocation in bytes (default: 16 MiB).
    pub memory_limit_bytes: usize,
    /// Maximum Lua VM instructions executed per evaluation (default: 1,000,000).
    pub max_instructions: u64,
    /// Instruction hook check interval (default: 1,000 instructions).
    pub hook_step: u32,
    /// Maximum nested `require` recursion depth (default: 16).
    pub max_require_depth: usize,
    /// Maximum nested Lua table depth when materializing AST values (default: 32).
    pub max_table_depth: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 16 * 1024 * 1024,
            max_instructions: 1_000_000,
            hook_step: 1_000,
            max_require_depth: 16,
            max_table_depth: 32,
        }
    }
}

/// Read-only context exposed to Lua configuration files.
#[derive(Clone, Debug)]
pub struct SandboxContext {
    /// User's Omasium configuration directory (e.g. `~/.config/omasium`).
    pub config_dir: PathBuf,
    /// Hostname exposed as `omasium.host` (`docs/sync.md`).
    pub host_name: String,
    /// Resource limits for evaluation.
    pub limits: SandboxLimits,
}

/// Owned, lifetime-free representation of an evaluated Lua value.
///
/// Preserves the exact distinction between Lua booleans, integers, floats,
/// strings, sequence items, and string-keyed maps (avoiding JSON empty-table
/// ambiguity).
#[derive(Clone, Debug, PartialEq)]
pub enum LuaVal {
    Nil,
    Bool(bool),
    Integer(i64),
    Number(f64),
    String(String),
    Table(LuaTable),
}

impl LuaVal {
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Nil => "nil",
            Self::Bool(_) => "boolean",
            Self::Integer(_) => "integer",
            Self::Number(_) => "number",
            Self::String(_) => "string",
            Self::Table(_) => "table",
        }
    }

    /// Converts an arbitrary Lua value (e.g. command `args` or lens overrides)
    /// into a `serde_json::Value`.
    pub fn to_json(&self) -> Result<serde_json::Value, String> {
        match self {
            Self::Nil => Ok(serde_json::Value::Null),
            Self::Bool(b) => Ok(serde_json::Value::Bool(*b)),
            Self::Integer(i) => Ok(serde_json::Value::Number((*i).into())),
            Self::Number(n) => serde_json::Number::from_f64(*n)
                .map(serde_json::Value::Number)
                .ok_or_else(|| "non-finite floating point number in Lua table".to_owned()),
            Self::String(s) => Ok(serde_json::Value::String(s.clone())),
            Self::Table(tbl) => {
                if tbl.is_empty() {
                    Ok(serde_json::Value::Object(serde_json::Map::new()))
                } else if tbl.is_pure_sequence() {
                    let mut arr = Vec::with_capacity(tbl.sequence.len());
                    for item in &tbl.sequence {
                        arr.push(item.to_json()?);
                    }
                    Ok(serde_json::Value::Array(arr))
                } else if tbl.sequence.is_empty() {
                    let mut map = serde_json::Map::new();
                    for (k, v) in &tbl.entries {
                        map.insert(k.clone(), v.to_json()?);
                    }
                    Ok(serde_json::Value::Object(map))
                } else {
                    Err("mixed array and map keys in Lua table".to_owned())
                }
            }
        }
    }
}

/// Owned representation of a Lua table separating 1-based sequence items and
/// string-keyed map entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LuaTable {
    pub sequence: Vec<LuaVal>,
    pub entries: BTreeMap<String, LuaVal>,
    pub has_non_string_non_seq_keys: bool,
}

impl LuaTable {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sequence.is_empty() && self.entries.is_empty() && !self.has_non_string_non_seq_keys
    }

    #[must_use]
    pub fn is_pure_sequence(&self) -> bool {
        self.entries.is_empty() && !self.has_non_string_non_seq_keys
    }

    #[must_use]
    pub fn is_pure_map(&self) -> bool {
        self.sequence.is_empty() && !self.has_non_string_non_seq_keys
    }
}

/// Output of evaluating a Lua configuration script inside the sandbox.
#[derive(Clone, Debug)]
pub struct EvalOutput {
    pub root: LuaTable,
    pub loaded_helpers: Vec<PathBuf>,
    pub warnings: Vec<ConfigDiagnostic>,
}

const SANDBOX_ERR_PREFIX: &str = "OMASIUM_SANDBOX_VIOLATION: ";
const LIMIT_ERR_PREFIX: &str = "OMASIUM_RESOURCE_LIMIT: ";

struct RequireState {
    config_dir: PathBuf,
    loaded: HashMap<String, RegistryKey>,
    loading: HashSet<String>,
    loaded_files: Vec<PathBuf>,
    depth: usize,
    max_depth: usize,
}

/// Evaluates a Lua configuration chunk inside a strict sandboxed Lua 5.4 VM.
pub fn evaluate_lua_config(
    source: &str,
    source_path: Option<&Path>,
    ctx: &SandboxContext,
) -> Result<EvalOutput, ConfigDiagnostic> {
    let stdlib = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
    let lua = Lua::new_with(stdlib, LuaOptions::default()).map_err(|err| {
        ConfigDiagnostic::error(
            DiagnosticKind::RuntimeError,
            source_path.map(Path::to_path_buf),
            None,
            None::<String>,
            format!("failed to initialize Lua 5.4 VM: {err}"),
        )
    })?;

    // Apply VM memory limit before evaluating untrusted Lua code.
    lua.set_memory_limit(ctx.limits.memory_limit_bytes)
        .map_err(|err| {
            ConfigDiagnostic::error(
                DiagnosticKind::RuntimeError,
                source_path.map(Path::to_path_buf),
                None,
                None::<String>,
                format!("failed to apply Lua memory limit: {err}"),
            )
        })?;

    // Strip all unsafe or host-escaping globals explicitly.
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

    // Replace `print` with a no-op so config files never write noise to stdout.
    let noop_print = lua
        .create_function(|_, _args: mlua::Variadic<Value>| Ok(()))
        .map_err(|err| map_lua_error(&err, source_path))?;
    globals
        .set("print", noop_print)
        .map_err(|err| map_lua_error(&err, source_path))?;

    // Install read-only `omasium` metadata global (`omasium.host`, etc.).
    install_omasium_global(&lua, ctx).map_err(|err| map_lua_error(&err, source_path))?;

    // Install strictly confined `require(modname)` limited to `ctx.config_dir`.
    let require_state = Rc::new(RefCell::new(RequireState {
        config_dir: ctx.config_dir.clone(),
        loaded: HashMap::new(),
        loading: HashSet::new(),
        loaded_files: Vec::new(),
        depth: 0,
        max_depth: ctx.limits.max_require_depth,
    }));
    install_sandboxed_require(&lua, Rc::clone(&require_state))
        .map_err(|err| map_lua_error(&err, source_path))?;

    // Enforce bounded instruction budget via hook so infinite loops terminate cleanly.
    let executed = Arc::new(AtomicU64::new(0));
    let max_instructions = ctx.limits.max_instructions;
    let hook_step = ctx.limits.hook_step.max(1);
    let executed_hook = Arc::clone(&executed);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(hook_step),
        move |_lua, _debug| {
            let count = executed_hook.fetch_add(u64::from(hook_step), Ordering::Relaxed)
                + u64::from(hook_step);
            if count > max_instructions {
                return Err(mlua::Error::RuntimeError(format!(
                    "{LIMIT_ERR_PREFIX}Lua evaluation exceeded instruction limit ({max_instructions} instructions)"
                )));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|err| map_lua_error(&err, source_path))?;

    let chunk_name = source_path
        .map(|p| format!("@{}", p.display()))
        .unwrap_or_else(|| "@config.lua".to_owned());

    let value = lua
        .load(source)
        .set_name(&chunk_name)
        .set_mode(ChunkMode::Text)
        .eval::<Value>()
        .map_err(|err| map_lua_error(&err, source_path))?;

    // Remove the instruction hook before Rust-side table materialization.
    lua.remove_hook();

    let Value::Table(root_table) = value else {
        return Err(ConfigDiagnostic::error(
            DiagnosticKind::InvalidType,
            source_path.map(Path::to_path_buf),
            None,
            None::<String>,
            format!(
                "configuration file must return a Lua table, got {}",
                value.type_name()
            ),
        ));
    };

    let mut active_tables = HashSet::new();
    let root = convert_lua_table(
        &root_table,
        0,
        ctx.limits.max_table_depth,
        &mut active_tables,
    )
    .map_err(|msg| {
        ConfigDiagnostic::error(
            DiagnosticKind::InvalidValue,
            source_path.map(Path::to_path_buf),
            None,
            None::<String>,
            msg,
        )
    })?;

    let loaded_helpers = require_state.borrow().loaded_files.clone();
    Ok(EvalOutput {
        root,
        loaded_helpers,
        warnings: Vec::new(),
    })
}

fn install_omasium_global(lua: &Lua, ctx: &SandboxContext) -> mlua::Result<()> {
    let inner = lua.create_table()?;
    inner.set("host", ctx.host_name.as_str())?;
    inner.set("config_dir", ctx.config_dir.to_string_lossy().as_ref())?;
    inner.set("version", crate::schema::SUPPORTED_CONFIG_VERSION)?;

    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", inner)?;
    meta.set(
        "__newindex",
        lua.create_function(
            |_, (_tbl, key, _val): (Table, Value, Value)| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError(format!(
                    "{SANDBOX_ERR_PREFIX}cannot mutate read-only global `omasium.{}`",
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

fn install_sandboxed_require(lua: &Lua, state: Rc<RefCell<RequireState>>) -> mlua::Result<()> {
    let require_fn = lua.create_function(move |lua, modname: String| {
        // Return cached module if already loaded.
        if let Some(cached_val) = {
            let st = state.borrow();
            st.loaded
                .get(&modname)
                .map(|key| lua.registry_value::<Value>(key))
        } {
            return cached_val;
        }

        let helper_path = {
            let st = state.borrow();
            if st.loading.contains(&modname) {
                return Err(mlua::Error::RuntimeError(format!(
                    "{SANDBOX_ERR_PREFIX}circular require detected for `{modname}`"
                )));
            }
            if st.depth >= st.max_depth {
                return Err(mlua::Error::RuntimeError(format!(
                    "{LIMIT_ERR_PREFIX}require nesting depth exceeded ({})",
                    st.max_depth
                )));
            }
            resolve_sandboxed_helper(&st.config_dir, &modname)
                .map_err(|msg| mlua::Error::RuntimeError(format!("{SANDBOX_ERR_PREFIX}{msg}")))?
        };

        let helper_source = std::fs::read_to_string(&helper_path).map_err(|err| {
            mlua::Error::RuntimeError(format!(
                "{SANDBOX_ERR_PREFIX}failed to read helper `{}`: {err}",
                helper_path.display()
            ))
        })?;

        {
            let mut st = state.borrow_mut();
            st.loading.insert(modname.clone());
            st.depth += 1;
        }

        let chunk_name = format!("@{}", helper_path.display());
        let eval_res = lua
            .load(&helper_source)
            .set_name(&chunk_name)
            .set_mode(ChunkMode::Text)
            .eval::<Value>();

        {
            let mut st = state.borrow_mut();
            st.loading.remove(&modname);
            st.depth = st.depth.saturating_sub(1);
        }

        let result = eval_res?;
        let cached = if matches!(result, Value::Nil) {
            Value::Boolean(true)
        } else {
            result.clone()
        };
        let key = lua.create_registry_value(cached)?;
        {
            let mut st = state.borrow_mut();
            st.loaded.insert(modname, key);
            if !st.loaded_files.contains(&helper_path) {
                st.loaded_files.push(helper_path);
            }
        }
        Ok(result)
    })?;

    lua.globals().set("require", require_fn)?;
    Ok(())
}

/// Resolves a module name to a `.lua` file strictly inside `config_dir`.
///
/// Rejects path traversal (`..`), slashes, backslashes, absolute paths,
/// non-Lua extensions, and symlinks resolving outside `config_dir`.
pub(crate) fn resolve_sandboxed_helper(
    config_dir: &Path,
    modname: &str,
) -> Result<PathBuf, String> {
    if modname.is_empty() {
        return Err("require module name cannot be empty".to_owned());
    }
    if modname.contains('/')
        || modname.contains('\\')
        || modname.contains('\0')
        || modname.starts_with('.')
        || modname.ends_with('.')
        || modname.contains("..")
    {
        return Err(format!(
            "require `{modname}` rejected: only dot-separated helper names inside the user config directory are allowed"
        ));
    }

    let mut rel = PathBuf::new();
    for segment in modname.split('.') {
        if segment.is_empty()
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "require `{modname}` contains disallowed segment `{segment}`"
            ));
        }
        rel.push(segment);
    }

    let canonical_root = std::fs::canonicalize(config_dir).map_err(|_| {
        format!(
            "cannot resolve helper `{modname}`: user config directory `{}` does not exist",
            config_dir.display()
        )
    })?;

    let mut candidate_file = canonical_root.join(&rel);
    candidate_file.set_extension("lua");

    let candidate_init = canonical_root.join(&rel).join("init.lua");

    let chosen = if candidate_file.exists() {
        candidate_file
    } else if candidate_init.exists() {
        candidate_init
    } else {
        return Err(format!(
            "helper module `{modname}` not found inside user config directory `{}`",
            canonical_root.display()
        ));
    };

    let canonical_chosen = std::fs::canonicalize(&chosen).map_err(|err| {
        format!(
            "failed to resolve helper `{modname}` path `{}`: {err}",
            chosen.display()
        )
    })?;

    if !canonical_chosen.starts_with(&canonical_root) {
        return Err(format!(
            "require `{modname}` resolved outside user config directory (`{}`)",
            canonical_chosen.display()
        ));
    }

    if !canonical_chosen.is_file() {
        return Err(format!(
            "require `{modname}` target `{}` is not a regular file",
            canonical_chosen.display()
        ));
    }

    Ok(canonical_chosen)
}

fn convert_lua_value(
    value: &Value,
    depth: usize,
    max_depth: usize,
    active_tables: &mut HashSet<usize>,
) -> Result<LuaVal, String> {
    match value {
        Value::Nil => Ok(LuaVal::Nil),
        Value::Boolean(b) => Ok(LuaVal::Bool(*b)),
        Value::Integer(i) => Ok(LuaVal::Integer(*i)),
        Value::Number(n) => Ok(LuaVal::Number(*n)),
        Value::String(s) => s
            .to_str()
            .map(|borrowed| LuaVal::String(borrowed.to_owned()))
            .map_err(|_| "configuration contains non-UTF-8 Lua string".to_owned()),
        Value::Table(tbl) => {
            let converted = convert_lua_table(tbl, depth + 1, max_depth, active_tables)?;
            Ok(LuaVal::Table(converted))
        }
        other => Err(format!(
            "unsupported Lua value type `{}` in configuration table",
            other.type_name()
        )),
    }
}

fn convert_lua_table(
    table: &Table,
    depth: usize,
    max_depth: usize,
    active_tables: &mut HashSet<usize>,
) -> Result<LuaTable, String> {
    if depth > max_depth {
        return Err(format!(
            "Lua configuration table nesting exceeded limit ({max_depth})"
        ));
    }

    let ptr = table.to_pointer() as usize;
    if !active_tables.insert(ptr) {
        return Err("cyclic table reference in Lua configuration".to_owned());
    }

    let mut int_entries: BTreeMap<i64, LuaVal> = BTreeMap::new();
    let mut string_entries: BTreeMap<String, LuaVal> = BTreeMap::new();
    let mut has_other_keys = false;

    let res = (|| -> Result<(), String> {
        for pair in table.pairs::<Value, Value>() {
            let (k, v) = pair.map_err(|err| format!("failed reading Lua table entry: {err}"))?;
            let converted_val = convert_lua_value(&v, depth, max_depth, active_tables)?;
            match k {
                Value::Integer(idx) if idx >= 1 => {
                    int_entries.insert(idx, converted_val);
                }
                Value::String(s) => {
                    let key_str = s
                        .to_str()
                        .map_err(|_| "non-UTF-8 table key in Lua configuration".to_owned())?
                        .to_owned();
                    string_entries.insert(key_str, converted_val);
                }
                _ => {
                    has_other_keys = true;
                }
            }
        }
        Ok(())
    })();

    active_tables.remove(&ptr);
    res?;

    // Check whether integer keys form a dense 1..=N sequence.
    let mut sequence = Vec::new();
    if !int_entries.is_empty() {
        let contiguous = (1i64..)
            .zip(int_entries.keys())
            .all(|(expected, &idx)| idx == expected);
        if contiguous {
            sequence.reserve(int_entries.len());
            for (_, v) in int_entries {
                sequence.push(v);
            }
        } else {
            has_other_keys = true;
        }
    }

    Ok(LuaTable {
        sequence,
        entries: string_entries,
        has_non_string_non_seq_keys: has_other_keys,
    })
}

fn map_lua_error(err: &mlua::Error, source_path: Option<&Path>) -> ConfigDiagnostic {
    let raw = err.to_string();
    let (parsed_file, parsed_line) = extract_lua_location(&raw);
    let file = parsed_file.or_else(|| source_path.map(Path::to_path_buf));

    let kind = match err {
        mlua::Error::SyntaxError { .. } => DiagnosticKind::SyntaxError,
        mlua::Error::MemoryError(_) => DiagnosticKind::ResourceLimitExceeded,
        _ if raw.contains(LIMIT_ERR_PREFIX) => DiagnosticKind::ResourceLimitExceeded,
        _ if raw.contains(SANDBOX_ERR_PREFIX) => DiagnosticKind::SandboxViolation,
        _ if is_sandbox_nil_global_access(&raw) => DiagnosticKind::SandboxViolation,
        _ => DiagnosticKind::RuntimeError,
    };

    let cleaned_msg = raw
        .replace(SANDBOX_ERR_PREFIX, "")
        .replace(LIMIT_ERR_PREFIX, "");

    ConfigDiagnostic::error(kind, file, parsed_line, None::<String>, cleaned_msg)
}

fn is_sandbox_nil_global_access(msg: &str) -> bool {
    let stripped_globals = [
        "global 'os'",
        "global 'io'",
        "global 'package'",
        "global 'debug'",
        "global 'dofile'",
        "global 'loadfile'",
        "global 'load'",
    ];
    stripped_globals.iter().any(|pat| msg.contains(pat))
}

/// Extracts `(Option<PathBuf>, Option<u32>)` from standard Lua error locations
/// such as `syntax error: /path/config.lua:14: unexpected symbol` or
/// `runtime error: /path/config.lua:7: attempt to index a nil value`.
pub(crate) fn extract_lua_location(msg: &str) -> (Option<PathBuf>, Option<u32>) {
    let first_line = msg.lines().next().unwrap_or(msg);
    // Strip optional leading mlua prefix like "syntax error: " or "runtime error: ".
    let body = first_line
        .strip_prefix("syntax error: ")
        .or_else(|| first_line.strip_prefix("runtime error: "))
        .unwrap_or(first_line)
        .trim();

    // Look for `<file>:<digits>:` pattern.
    let bytes = body.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' {
            let rest = &body[idx + 1..];
            if let Some(next_colon) = rest.find(':') {
                let line_part = &rest[..next_colon];
                if !line_part.is_empty()
                    && line_part.chars().all(|c| c.is_ascii_digit())
                    && let Ok(line_num) = line_part.parse::<u32>()
                {
                    let raw_file = body[..idx].trim();
                    let file_clean = raw_file
                        .strip_prefix("[string \"")
                        .and_then(|s| s.strip_suffix("\"]"))
                        .unwrap_or(raw_file)
                        .trim_start_matches('@');
                    let file = if file_clean.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(file_clean))
                    };
                    return (file, Some(line_num));
                }
            }
        }
    }
    (None, None)
}

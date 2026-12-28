//! Standalone lightweight pure-Rust CLI client for Omasium (`omasium-ctl`).
//!
//! Zero GPUI, zero Chromium/CEF dependencies: talks over `omasium-broker`'s
//! Unix domain socket for live browser actions, and executes local catalog
//! discovery, Lua config validation, DOM-to-Markdown extraction, owner-only
//! notes, and read-only Linux vault/passkey diagnostics directly (`docs/cli.md`).

mod desktop;
use clap::{Args, Parser, Subcommand, ValueEnum};
use omasium_broker::{
    BrokerClient, ClientHandshake, GrantToken, LoanToken, PairingToken, default_socket_path,
};
use omasium_config::ConfigManager;
use omasium_extract::{ExtractMode, ExtractOptions, HeaderFormat, extract_html};
use omasium_notes::{NoteAccessContext, NoteKey, NotesStore};
use omasium_protocol::{
    ActionCatalog, ActionDomain, ActionError, ActionId, ActionRequest, ActionResponse,
    ActionStatus, ApprovalMode, EXIT_INVALID_REQUEST, EXIT_OK, EXIT_UNSUPPORTED, PROTOCOL_VERSION,
    TargetRef, describe_action,
};
use omasium_vault::{
    PasskeyCheckPaths, VaultSetupPaths, inspect_passkey_environment, inspect_vault_setup,
};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight pure-Rust CLI for Omasium (zero GPUI/CEF dependencies).
#[derive(Debug, Parser)]
#[command(
    name = "omasium-ctl",
    version,
    about = "Lightweight Omasium CLI client (catalog discovery, live IPC, config, extract, notes, vault & passkey diagnostics)"
)]
pub struct Cli {
    /// Emit machine-readable JSON on stdout.
    #[arg(long, global = true)]
    pub json: bool,

    /// Override the Omasium configuration directory (defaults to $XDG_CONFIG_HOME/omasium).
    #[arg(long, global = true)]
    pub config_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage web apps, default browser selection and live tab discovery.
    Desktop {
        #[command(subcommand)]
        subcommand: desktop::DesktopCommand,
    },
    /// List public action definitions in the unified catalog.
    Commands {
        /// Optional domain filter (e.g. tab, window, organization, note, auth, panel).
        #[arg(long)]
        domain: Option<String>,
    },

    /// Describe parameters, targets, authority, events, and examples for an action.
    Describe {
        /// Action ID to describe (e.g. tab.open, note.append, setup.vault).
        action: String,
    },

    /// Execute a live action against a running Omasium broker over Unix domain socket IPC.
    Call(Box<CallArgs>),

    /// Inspect and validate sandboxed Lua configuration (`config.lua`).
    Config {
        #[command(subcommand)]
        subcommand: ConfigCommand,
    },

    /// Extract canonical GitHub-Flavored Markdown from an HTML file (or `-` for stdin).
    Extract(ExtractArgs),

    /// Manage owner-only plain Markdown Page and Workspace notes.
    Note {
        #[command(subcommand)]
        subcommand: NoteCommand,
    },

    /// Run read-only host setup diagnostics (e.g. `setup vault`).
    Setup {
        #[command(subcommand)]
        subcommand: SetupCommand,
    },

    /// Run read-only authentication and passkey environment diagnostics.
    Auth {
        #[command(subcommand)]
        subcommand: AuthCommand,
    },

    /// Run a sandboxed Lua 5.4 Playwright-style automation workflow (`workflow.run`) or list workflows.
    Run(RunArgs),

    /// Inspect or trigger local-first CRDT multi-device sync (`sync.status`, `sync.now`, `sync.export`, `sync.import`).
    Sync {
        #[command(subcommand)]
        subcommand: SyncCommand,
    },

    /// Inspect, test, and manage declarative external link (`xdg-open`) site-routing rules.
    Route {
        #[command(subcommand)]
        subcommand: RouteCommand,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AuthKindArg {
    Owner,
    External,
    Organize,
    Loan,
}

#[derive(Debug, Args)]
pub struct CallArgs {
    /// Canonical action ID (e.g. `window.open`, `tab.list`, `commands`).
    pub action: String,

    /// Unix domain socket path (defaults to $OMASIUM_SOCKET or $XDG_RUNTIME_DIR/omasium/broker.sock).
    #[arg(long)]
    pub socket: Option<PathBuf>,

    /// Bearer token (`omap_*` owner pairing, `omag_*` organize grant, `omal_*` loan).
    /// Falls back to $OMASIUM_TOKEN or $OMASIUM_SESSION_TOKEN.
    #[arg(long)]
    pub token: Option<String>,

    /// Explicit authentication handshake mode (auto-detected from token prefix if omitted).
    #[arg(long, value_enum)]
    pub auth_kind: Option<AuthKindArg>,

    /// Reuse this external client ID for approval, supervision.status and subsequent calls.
    #[arg(long, default_value = "omasium-ctl")]
    pub client_id: String,

    /// JSON object of action arguments.
    #[arg(long, default_value = "{}", allow_hyphen_values = true)]
    pub args: String,

    /// Explicit request ID (auto-generated when omitted).
    #[arg(long)]
    pub request_id: Option<String>,

    #[arg(long)]
    pub window: Option<String>,

    #[arg(long)]
    pub tab: Option<String>,

    #[arg(long)]
    pub workspace: Option<String>,

    #[arg(long)]
    pub profile: Option<String>,

    #[arg(long)]
    pub folder: Option<String>,

    #[arg(long)]
    pub pin: Option<String>,

    #[arg(long)]
    pub split_pair: Option<String>,

    #[arg(long)]
    pub batch: Option<String>,

    #[arg(long)]
    pub host: Option<String>,

    #[arg(long)]
    pub document: Option<u64>,

    #[arg(long)]
    pub session: Option<String>,

    /// Interactive convenience flag targeting the focused tab/window (denied to external clients).
    #[arg(long)]
    pub focused: bool,

    /// Preview an atomic batch action without mutating live browser state.
    #[arg(long)]
    pub dry_run: bool,

    /// Ask for browsing access in Omasium. Check supervision.status with the same --client-id.
    #[arg(long)]
    pub request_approval: bool,

    /// Per-request read timeout in milliseconds.
    #[arg(long)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the active `config.lua` path.
    Path,
    /// Print the commented starter Lua configuration template.
    Defaults,
    /// Dry-run evaluate and validate a Lua configuration file without mutating live state.
    Check {
        /// Optional explicit path to a Lua configuration file (defaults to user `config.lua`).
        file: Option<PathBuf>,
    },
    /// Print effective validated configuration and per-field provenance.
    Show {
        /// Optional explicit path to a Lua configuration file.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Resolve a dotted configuration key (e.g. `notes.dir`, `vault.clear_clipboard_secs`) and its source.
    Get {
        /// Dotted configuration field path.
        key: String,
        /// Optional explicit path to a Lua configuration file.
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExtractModeArg {
    Article,
    Full,
    Selection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum HeaderFormatArg {
    None,
    SourceHeader,
    Frontmatter,
}

#[derive(Debug, Args)]
pub struct ExtractArgs {
    /// HTML file path (or `-` to read HTML from stdin).
    pub html_file: PathBuf,

    /// Extraction scope (`article`, `full`, or `selection`).
    #[arg(long, value_enum, default_value_t = ExtractModeArg::Article)]
    pub mode: ExtractModeArg,

    /// Document base URL used for relative link resolution and site-shape detection.
    #[arg(long)]
    pub base_url: Option<String>,

    /// Optional header prepended to emitted Markdown.
    #[arg(long, value_enum, default_value_t = HeaderFormatArg::None)]
    pub header: HeaderFormatArg,

    /// Keep tracking query parameters instead of stripping them.
    #[arg(long)]
    pub keep_tracking_params: bool,
}

#[derive(Debug, Args)]
pub struct NoteTargetArgs {
    /// Override `notes.dir` instead of reading from `config.lua`.
    #[arg(long)]
    pub dir: Option<PathBuf>,

    /// Page note keyed by cleaned canonical URL.
    #[arg(long)]
    pub url: Option<String>,

    /// Page note bound to a persistent PinId (`pin_<ULID>`).
    #[arg(long)]
    pub pin: Option<String>,

    /// Workspace scratchpad note (`ws-<slug>.md`).
    #[arg(long)]
    pub workspace: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum NoteCommand {
    /// Resolve the deterministic `.md` file path and presence status for a note.
    Path(NoteTargetArgs),
    /// Read the plain UTF-8 Markdown contents of an owner-only note.
    Read(NoteTargetArgs),
    /// Append Markdown text or a formatted blockquote selection + source citation to a note.
    Append {
        #[command(flatten)]
        target: NoteTargetArgs,

        /// Plain Markdown text to append.
        #[arg(long, allow_hyphen_values = true)]
        text: Option<String>,

        /// Quoted page selection text (formatted as a Markdown blockquote with source citation).
        #[arg(long, allow_hyphen_values = true)]
        quote: Option<String>,

        /// Source URL for `--quote` (defaults to `--url` when omitted).
        #[arg(long)]
        source_url: Option<String>,

        /// Mark this write as originating from a Private window.
        #[arg(long)]
        private: bool,

        /// Explicit human confirmation required when writing from a Private window (`--private`).
        #[arg(long)]
        confirm_private_write: bool,
    },
    /// List all plain `.md` notes inside `notes.dir`.
    List {
        /// Override `notes.dir` instead of reading from `config.lua`.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SetupCommand {
    /// Read-only inspection of Linux NativeMessagingHosts, 1Password allowlist, and local vault CLIs.
    Vault(SetupVaultArgs),
}

#[derive(Debug, Args)]
pub struct SetupVaultArgs {
    /// Override `~/.config/omasium/NativeMessagingHosts` path (for diagnostics/testing).
    #[arg(long)]
    pub omasium_hosts_dir: Option<PathBuf>,

    /// Override `/etc/omasium/native-messaging-hosts` path.
    #[arg(long)]
    pub system_hosts_dir: Option<PathBuf>,

    /// Override `~/.config/chromium/NativeMessagingHosts` path.
    #[arg(long)]
    pub chromium_hosts_dir: Option<PathBuf>,

    /// Disable inspecting the opt-in Chromium native messaging fallback directory.
    #[arg(long)]
    pub no_chromium_hosts: bool,

    /// Override `/etc/1password/custom_allowed_browsers` path.
    #[arg(long)]
    pub onepassword_allowlist: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Read-only Linux passkey environment check (`/dev/hidraw*`, BlueZ, and MV3 Main World conflicts).
    PasskeyCheck(PasskeyCheckArgs),
}

#[derive(Debug, Args)]
pub struct PasskeyCheckArgs {
    /// Override `~/.local/share/omasium/profiles` directory for MV3 manifest conflict scanning.
    #[arg(long)]
    pub profiles_dir: Option<PathBuf>,

    /// Override `/dev` directory for `hidraw*` scanning.
    #[arg(long)]
    pub dev_dir: Option<PathBuf>,

    /// Override `/sys/class/hidraw` directory.
    #[arg(long)]
    pub sys_hidraw_dir: Option<PathBuf>,

    /// Override `/sys/class/bluetooth` directory.
    #[arg(long)]
    pub sys_bluetooth_dir: Option<PathBuf>,

    /// Override `/run/dbus/system_bus_socket` path.
    #[arg(long)]
    pub dbus_socket: Option<PathBuf>,

    /// Override `/proc` directory.
    #[arg(long)]
    pub proc_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Path to a `.lua` workflow file, `-` for stdin, or a discovered workflow name under `~/.config/omasium/workflows/`.
    pub script: Option<String>,

    /// List discovered workflows under `~/.config/omasium/workflows/*.lua` without running.
    #[arg(long)]
    pub list: bool,

    /// Target tab ID (defaults to active focused tab when omitted).
    #[arg(long)]
    pub tab: Option<String>,

    /// Unix domain socket path (defaults to $OMASIUM_SOCKET or $XDG_RUNTIME_DIR/omasium/broker.sock).
    #[arg(long)]
    pub socket: Option<PathBuf>,

    /// Bearer token (`omap_*` owner pairing token; falls back to $OMASIUM_TOKEN).
    #[arg(long)]
    pub token: Option<String>,

    /// Workflow timeout in milliseconds.
    #[arg(long, default_value_t = 15_000)]
    pub timeout_ms: u64,
}

#[derive(Debug, Subcommand)]
pub enum SyncCommand {
    /// Show sync transport status, device ID, local op sequence, and live entity counts.
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        token: Option<String>,
    },
    /// Trigger an immediate sync push/pull + HLC CRDT merge.
    Now {
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        token: Option<String>,
    },
    /// Export a verified plaintext or passphrase-encrypted delta sync bundle.
    Export {
        path: PathBuf,
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        token: Option<String>,
    },
    /// Import and CRDT-merge a delta sync bundle.
    Import {
        path: PathBuf,
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum RouteCommand {
    /// Dry-run the 4-stage external URL routing pipeline (hygiene -> OAuth guard -> rules -> reuse).
    Test {
        url: String,
        #[arg(long)]
        source_app: Option<String>,
    },
    /// List effective site-routing rules (`config.lua` + `routing.toml`).
    List,
    /// Add or update a persistent site-routing rule in `~/.config/omasium/routing.toml`.
    Add {
        #[arg(long)]
        host: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        path: Option<String>,
    },
    /// Remove a saved rule by ID from `~/.config/omasium/routing.toml`.
    Remove { id: String },
}

/// Execute a parsed [`Cli`] command, writing data to `stdout` and diagnostics to `stderr`.
///
/// Returns a stable process exit code from `omasium-protocol` (`EXIT_OK`, `EXIT_INVALID_REQUEST`,
/// `EXIT_PENDING_DECISION`, `EXIT_DENIED`, `EXIT_UNSUPPORTED`, `EXIT_STALE_TARGET`,
/// `EXIT_TIMEOUT`, `EXIT_DISCONNECTED`).
pub fn execute<W1: Write, W2: Write>(cli: Cli, stdout: &mut W1, stderr: &mut W2) -> i32 {
    let json_mode = cli.json;
    let config_dir = cli
        .config_dir
        .unwrap_or_else(ConfigManager::resolve_user_config_dir);

    match cli.command {
        Command::Desktop { subcommand } => {
            desktop::execute(&config_dir, subcommand, json_mode, stdout, stderr)
        }
        Command::Commands { domain } => cmd_commands(domain.as_deref(), json_mode, stdout, stderr),
        Command::Describe { action } => cmd_describe(&action, json_mode, stdout, stderr),
        Command::Call(args) => cmd_call(*args, json_mode, stdout, stderr),
        Command::Config { subcommand } => {
            cmd_config(&config_dir, subcommand, json_mode, stdout, stderr)
        }
        Command::Extract(args) => cmd_extract(args, json_mode, stdout, stderr),
        Command::Note { subcommand } => {
            cmd_note(&config_dir, subcommand, json_mode, stdout, stderr)
        }
        Command::Setup { subcommand } => cmd_setup(subcommand, json_mode, stdout),
        Command::Auth { subcommand } => cmd_auth(subcommand, json_mode, stdout),
        Command::Run(args) => cmd_run(&config_dir, args, json_mode, stdout, stderr),
        Command::Sync { subcommand } => {
            cmd_sync(&config_dir, subcommand, json_mode, stdout, stderr)
        }
        Command::Route { subcommand } => {
            cmd_route(&config_dir, subcommand, json_mode, stdout, stderr)
        }
    }
}

fn write_json<W: Write>(out: &mut W, value: &impl serde::Serialize) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(encoded) => {
            let _ = writeln!(out, "{encoded}");
            EXIT_OK
        }
        Err(_) => EXIT_INVALID_REQUEST,
    }
}

fn emit_error<W1: Write, W2: Write>(
    json_mode: bool,
    exit_code: i32,
    code: &str,
    message: &str,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    if json_mode {
        let payload = json!({
            "protocol_version": PROTOCOL_VERSION,
            "ok": false,
            "exit_code": exit_code,
            "error": {
                "code": code,
                "message": message,
            }
        });
        let _ = write_json(stdout, &payload);
    } else {
        let _ = writeln!(stderr, "error [{code}]: {message}");
    }
    exit_code
}

// ---------------------------------------------------------------------------
// 1. Local Catalog Discovery (`commands`, `describe`)
// ---------------------------------------------------------------------------

fn parse_domain(raw: &str) -> Option<ActionDomain> {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    serde_json::from_value(Value::String(normalized)).ok()
}

fn cmd_commands<W1: Write, W2: Write>(
    domain: Option<&str>,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let catalog = ActionCatalog::standard();
    let specs = match domain {
        Some(raw) => {
            let Some(parsed) = parse_domain(raw) else {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "invalid_domain",
                    &format!("unknown action domain '{raw}'"),
                    stdout,
                    stderr,
                );
            };
            catalog.list_by_domain(parsed)
        }
        None => catalog.list(),
    };

    if json_mode {
        return write_json(
            stdout,
            &json!({
                "protocol_version": PROTOCOL_VERSION,
                "count": specs.len(),
                "actions": specs,
            }),
        );
    }

    for spec in specs {
        let auth = serde_json::to_value(spec.authority)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        let _ = writeln!(stdout, "{:<32} {:<22} {}", spec.id, auth, spec.summary);
    }
    EXIT_OK
}

fn cmd_describe<W1: Write, W2: Write>(
    action: &str,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let Some(spec) = describe_action(action) else {
        return emit_error(
            json_mode,
            EXIT_UNSUPPORTED,
            "unknown_action",
            &format!("unknown action '{action}'"),
            stdout,
            stderr,
        );
    };

    if json_mode {
        return write_json(
            stdout,
            &json!({
                "protocol_version": PROTOCOL_VERSION,
                "spec": spec,
            }),
        );
    }

    let _ = writeln!(stdout, "Action:      {}", spec.id);
    let _ = writeln!(stdout, "Summary:     {}", spec.summary);
    if spec.description != spec.summary {
        let _ = writeln!(stdout, "Description: {}", spec.description);
    }
    let _ = writeln!(stdout, "Domain:      {:?}", spec.domain);
    let _ = writeln!(stdout, "Authority:   {:?}", spec.authority);
    let _ = writeln!(stdout, "Private:     {:?}", spec.private_window_policy);
    let _ = writeln!(
        stdout,
        "External:    {}",
        if spec.forbids_external_clients {
            "forbidden"
        } else {
            "governed"
        }
    );
    if let Some(shortcut) = &spec.default_shortcut {
        let _ = writeln!(stdout, "Shortcut:    {shortcut}");
    }
    if !spec.params.is_empty() {
        let _ = writeln!(stdout, "Parameters:");
        for p in &spec.params {
            let req = if p.required { "required" } else { "optional" };
            let _ = writeln!(
                stdout,
                "  --{:<18} ({:?}, {req})  {}",
                p.name, p.param_type, p.description
            );
        }
    }
    if !spec.examples.is_empty() {
        let _ = writeln!(stdout, "Examples:");
        for ex in &spec.examples {
            let _ = writeln!(stdout, "  {ex}");
        }
    }
    EXIT_OK
}

// ---------------------------------------------------------------------------
// 2. Live Broker IPC (`call`)
// ---------------------------------------------------------------------------

fn resolve_handshake(args: &CallArgs) -> ClientHandshake {
    let env_token = std::env::var("OMASIUM_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("OMASIUM_SESSION_TOKEN")
                .ok()
                .filter(|s| !s.is_empty())
        });
    let token = args.token.clone().or(env_token);

    match args.auth_kind {
        Some(AuthKindArg::Owner) => {
            let resolved = token.or_else(|| {
                let sock = args
                    .socket
                    .clone()
                    .or_else(|| std::env::var_os("OMASIUM_SOCKET").map(PathBuf::from))
                    .unwrap_or_else(default_socket_path);
                let token_path = PathBuf::from(format!("{}.token", sock.display()));
                fs::read_to_string(token_path)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
            ClientHandshake::Owner {
                token: PairingToken::from_raw(resolved.unwrap_or_default()),
            }
        }
        Some(AuthKindArg::Organize) => ClientHandshake::OrganizeGrant {
            token: GrantToken::from_raw(token.unwrap_or_default()),
        },
        Some(AuthKindArg::Loan) => ClientHandshake::Loan {
            token: LoanToken::from_raw(token.unwrap_or_default()),
        },
        Some(AuthKindArg::External) => ClientHandshake::External {
            client_id: args.client_id.clone(),
        },
        None => match token {
            Some(raw) if raw.starts_with("omag_") => ClientHandshake::OrganizeGrant {
                token: GrantToken::from_raw(raw),
            },
            Some(raw) if raw.starts_with("omal_") => ClientHandshake::Loan {
                token: LoanToken::from_raw(raw),
            },
            Some(raw) => ClientHandshake::Owner {
                token: PairingToken::from_raw(raw),
            },
            None => ClientHandshake::External {
                client_id: args.client_id.clone(),
            },
        },
    }
}

fn cmd_call<W1: Write, W2: Write>(
    args: CallArgs,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let action_id = match ActionId::try_new(&args.action) {
        Ok(id) => id,
        Err(err) => {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "invalid_action_id",
                &err.to_string(),
                stdout,
                stderr,
            );
        }
    };

    let mut parsed_args: Value = match serde_json::from_str::<Value>(&args.args) {
        Ok(val) if val.is_object() => val,
        Ok(_) => {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "invalid_args",
                "--args must be a JSON object",
                stdout,
                stderr,
            );
        }
        Err(err) => {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "invalid_args_json",
                &format!("failed to parse --args JSON: {err}"),
                stdout,
                stderr,
            );
        }
    };

    let socket_path = args
        .socket
        .clone()
        .or_else(|| {
            std::env::var_os("OMASIUM_SOCKET")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(default_socket_path);

    let request_id = args.request_id.clone().unwrap_or_else(|| {
        let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("cli-{}-{seq}", std::process::id())
    });

    let mut target = TargetRef {
        window_id: args.window.clone(),
        tab_id: args.tab.clone(),
        workspace_id: args.workspace.clone(),
        profile_id: args.profile.clone(),
        folder_id: args.folder.clone(),
        pin_id: args.pin.clone(),
        split_pair_id: args.split_pair.clone(),
        batch_id: args.batch.clone(),
        host: args.host.clone(),
        document_id: args.document,
        session_id: args.session.clone(),
        use_focused: args.focused,
    };

    // With an explicit destination in --args (or --folder), --window remains a source guard.
    if matches!(action_id.as_str(), "tab.move" | "tab.attach")
        && parsed_args.get("window_id").is_none()
        && parsed_args.get("folder_id").is_none()
        && target.folder_id.is_none()
        && let Some(destination) = target.window_id.take()
    {
        parsed_args["window_id"] = Value::String(destination);
    }
    let mut req = ActionRequest::new(request_id, action_id)
        .with_target(target)
        .with_args(parsed_args)
        .with_dry_run(args.dry_run)
        .with_approval_mode(if args.request_approval {
            ApprovalMode::RequestApproval
        } else {
            ApprovalMode::EnforceOnly
        });
    if let Some(ms) = args.timeout_ms {
        req = req.with_timeout_ms(ms);
    }

    let handshake = resolve_handshake(&args);
    let mut client = match BrokerClient::connect(&socket_path, handshake) {
        Ok(c) => c,
        Err(err) => {
            let status = err.to_action_status();
            let resp = ActionResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req.request_id.clone(),
                action: req.action.clone(),
                target: req.target.clone(),
                status,
                exit_code: status.exit_code(),
                result: None,
                error: Some(ActionError::new("broker_connect_failed", err.to_string())),
                decision_id: None,
                events: Vec::new(),
            };
            return emit_action_response(&resp, json_mode, stdout, stderr);
        }
    };

    match client.send(&req) {
        Ok(resp) => emit_action_response(&resp, json_mode, stdout, stderr),
        Err(err) => {
            let status = err.to_action_status();
            let resp = ActionResponse::err(&req, status, "broker_ipc_error", err.to_string());
            emit_action_response(&resp, json_mode, stdout, stderr)
        }
    }
}

fn emit_action_response<W1: Write, W2: Write>(
    resp: &ActionResponse,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    if json_mode {
        let _ = write_json(stdout, resp);
        return resp.exit_code;
    }

    if resp.status == ActionStatus::Ok {
        if let Some(result) = &resp.result {
            let _ = write_json(stdout, result);
        } else {
            let _ = writeln!(stdout, "ok ({})", resp.action);
        }
    } else {
        let code = resp
            .error
            .as_ref()
            .map_or("action_failed", |e| e.code.as_str());
        let msg = resp
            .error
            .as_ref()
            .map_or("action did not succeed", |e| e.message.as_str());
        if let Some(decision_id) = &resp.decision_id {
            let _ = writeln!(stderr, "pending [{decision_id}]: {msg}");
        } else {
            let _ = writeln!(stderr, "error [{code}]: {msg}");
        }
    }
    resp.exit_code
}

// ---------------------------------------------------------------------------
// 3. Lua Configuration (`config path|defaults|check|show|get`)
// ---------------------------------------------------------------------------

fn manager_for_config(config_dir: &Path, explicit_file: Option<&Path>) -> ConfigManager {
    if let Some(file) = explicit_file {
        let dir = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(config_dir)
            .to_path_buf();
        ConfigManager::new(dir).with_config_path(file.to_path_buf())
    } else {
        ConfigManager::new(config_dir.to_path_buf())
    }
}

fn cmd_config<W1: Write, W2: Write>(
    config_dir: &Path,
    subcommand: ConfigCommand,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    match subcommand {
        ConfigCommand::Path => {
            let mgr = ConfigManager::new(config_dir.to_path_buf());
            let path = mgr.config_path().to_path_buf();
            let exists = path.exists();
            if json_mode {
                write_json(stdout, &json!({ "path": path, "exists": exists }))
            } else {
                let _ = writeln!(stdout, "{}", path.display());
                EXIT_OK
            }
        }
        ConfigCommand::Defaults => {
            let tmpl = ConfigManager::defaults_template();
            if json_mode {
                write_json(stdout, &json!({ "template": tmpl }))
            } else {
                let _ = write!(stdout, "{tmpl}");
                EXIT_OK
            }
        }
        ConfigCommand::Check { file } => {
            if let Some(explicit) = &file
                && !explicit.exists()
            {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "config_not_found",
                    &format!("configuration file '{}' does not exist", explicit.display()),
                    stdout,
                    stderr,
                );
            }
            let mgr = manager_for_config(config_dir, file.as_deref());
            let check = mgr.check_file();
            let exit_code = if check.valid {
                EXIT_OK
            } else {
                EXIT_INVALID_REQUEST
            };

            if json_mode {
                let _ = write_json(
                    stdout,
                    &json!({
                        "valid": check.valid,
                        "path": mgr.config_path(),
                        "diagnostics": check.diagnostics,
                    }),
                );
                return exit_code;
            }

            if check.valid {
                let _ = writeln!(stdout, "ok: {}", mgr.config_path().display());
                for diag in &check.diagnostics {
                    let _ = writeln!(stderr, "{diag}");
                }
            } else {
                for diag in &check.diagnostics {
                    let _ = writeln!(stderr, "{diag}");
                }
            }
            exit_code
        }
        ConfigCommand::Show { file } => {
            if let Some(explicit) = &file
                && !explicit.exists()
            {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "config_not_found",
                    &format!("configuration file '{}' does not exist", explicit.display()),
                    stdout,
                    stderr,
                );
            }
            let mut mgr = manager_for_config(config_dir, file.as_deref());
            let outcome = mgr.load_initial();
            let mut show = mgr.show_json();
            if let Some(obj) = show.as_object_mut() {
                obj.insert(
                    "diagnostics".to_owned(),
                    serde_json::to_value(&outcome.diagnostics).unwrap_or(Value::Array(Vec::new())),
                );
            }

            if json_mode {
                let _ = write_json(stdout, &show);
                return EXIT_OK;
            }

            let _ = write_json(stdout, &show);
            for diag in &outcome.diagnostics {
                let _ = writeln!(stderr, "{diag}");
            }
            EXIT_OK
        }
        ConfigCommand::Get { key, file } => {
            if let Some(explicit) = &file
                && !explicit.exists()
            {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "config_not_found",
                    &format!("configuration file '{}' does not exist", explicit.display()),
                    stdout,
                    stderr,
                );
            }
            let mut mgr = manager_for_config(config_dir, file.as_deref());
            let _ = mgr.load_initial();
            let Some(explained) = mgr.get_value(&key) else {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "unknown_config_key",
                    &format!("unknown configuration key '{key}'"),
                    stdout,
                    stderr,
                );
            };
            if json_mode {
                write_json(stdout, &explained)
            } else {
                let _ = writeln!(
                    stdout,
                    "{} = {} ({:?})",
                    explained.field, explained.value, explained.source
                );
                EXIT_OK
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. DOM-to-Markdown Extraction (`extract`)
// ---------------------------------------------------------------------------

fn cmd_extract<W1: Write, W2: Write>(
    args: ExtractArgs,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let html = if args.html_file.as_os_str() == "-" {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "stdin_read_failed",
                &format!("failed to read HTML from stdin: {err}"),
                stdout,
                stderr,
            );
        }
        buf
    } else {
        match fs::read_to_string(&args.html_file) {
            Ok(s) => s,
            Err(err) => {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "file_read_failed",
                    &format!("failed to read '{}': {err}", args.html_file.display()),
                    stdout,
                    stderr,
                );
            }
        }
    };

    let options = ExtractOptions {
        mode: match args.mode {
            ExtractModeArg::Article => ExtractMode::Article,
            ExtractModeArg::Full => ExtractMode::Full,
            ExtractModeArg::Selection => ExtractMode::Selection,
        },
        base_url: args.base_url,
        header: match args.header {
            HeaderFormatArg::None => HeaderFormat::None,
            HeaderFormatArg::SourceHeader => HeaderFormat::SourceHeader,
            HeaderFormatArg::Frontmatter => HeaderFormat::Frontmatter,
        },
        strip_tracking_params: !args.keep_tracking_params,
        ..ExtractOptions::default()
    };

    let result = match extract_html(&html, &options) {
        Ok(res) => res,
        Err(err) => {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "extract_failed",
                &err.to_string(),
                stdout,
                stderr,
            );
        }
    };

    if json_mode {
        write_json(
            stdout,
            &json!({
                "markdown": result.markdown,
                "metadata": result.document.metadata,
                "report": result.report,
            }),
        )
    } else {
        let _ = write!(stdout, "{}", result.markdown);
        if !result.markdown.ends_with('\n') {
            let _ = writeln!(stdout);
        }
        EXIT_OK
    }
}

// ---------------------------------------------------------------------------
// 5. Owner-Only Notes (`note path|read|append|list`)
// ---------------------------------------------------------------------------

fn resolve_notes_store(config_dir: &Path, explicit_dir: Option<&Path>) -> NotesStore {
    if let Some(dir) = explicit_dir {
        NotesStore::new(dir)
    } else {
        let mut mgr = ConfigManager::new(config_dir.to_path_buf());
        let _ = mgr.load_initial();
        NotesStore::from_config(&mgr.config().notes)
    }
}

fn resolve_note_key(target: &NoteTargetArgs) -> Result<NoteKey, (i32, &'static str, String)> {
    let specified = usize::from(target.url.is_some())
        + usize::from(target.pin.is_some())
        + usize::from(target.workspace.is_some());
    if specified == 0 {
        return Err((
            EXIT_INVALID_REQUEST,
            "missing_note_target",
            "specify one of --url, --pin, or --workspace".to_owned(),
        ));
    }
    if target.workspace.is_some() && (target.url.is_some() || target.pin.is_some()) {
        return Err((
            EXIT_INVALID_REQUEST,
            "ambiguous_note_target",
            "--workspace cannot be combined with --url or --pin".to_owned(),
        ));
    }

    if let Some(ws) = &target.workspace {
        return NoteKey::for_workspace(ws).map_err(|err| {
            (
                err.to_action_status().exit_code(),
                "invalid_workspace_slug",
                err.to_string(),
            )
        });
    }
    if let Some(pin_str) = &target.pin {
        let pin_id = pin_str.parse().map_err(|err| {
            (
                EXIT_INVALID_REQUEST,
                "invalid_pin_id",
                format!("invalid pin ID '{pin_str}': {err}"),
            )
        })?;
        return Ok(NoteKey::for_pin(pin_id));
    }
    if let Some(url) = &target.url {
        return NoteKey::for_page_url(url).map_err(|err| {
            (
                err.to_action_status().exit_code(),
                "invalid_url",
                err.to_string(),
            )
        });
    }
    unreachable!("checked specified > 0")
}

fn cmd_note<W1: Write, W2: Write>(
    config_dir: &Path,
    subcommand: NoteCommand,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    match subcommand {
        NoteCommand::Path(target) => {
            let store = resolve_notes_store(config_dir, target.dir.as_deref());
            let key = match resolve_note_key(&target) {
                Ok(k) => k,
                Err((code, kind, msg)) => {
                    return emit_error(json_mode, code, kind, &msg, stdout, stderr);
                }
            };
            let path = match store.path_for(&key) {
                Ok(p) => p,
                Err(err) => {
                    return emit_error(
                        json_mode,
                        err.to_action_status().exit_code(),
                        "note_path_error",
                        &err.to_string(),
                        stdout,
                        stderr,
                    );
                }
            };
            let has_note = store.has_note(&key);
            if json_mode {
                write_json(
                    stdout,
                    &json!({
                        "key": key,
                        "path": path,
                        "has_note": has_note,
                    }),
                )
            } else {
                let _ = writeln!(stdout, "{}", path.display());
                EXIT_OK
            }
        }
        NoteCommand::Read(target) => {
            let store = resolve_notes_store(config_dir, target.dir.as_deref());
            let key = match resolve_note_key(&target) {
                Ok(k) => k,
                Err((code, kind, msg)) => {
                    return emit_error(json_mode, code, kind, &msg, stdout, stderr);
                }
            };
            let ctx = NoteAccessContext::local_owner();
            match store.read_note(&ctx, &key) {
                Ok(Some(doc)) => {
                    if json_mode {
                        write_json(stdout, &json!({ "exists": true, "note": doc }))
                    } else {
                        let _ = write!(stdout, "{}", doc.content);
                        EXIT_OK
                    }
                }
                Ok(None) => {
                    let path = store.path_for(&key).ok();
                    if json_mode {
                        write_json(
                            stdout,
                            &json!({
                                "exists": false,
                                "key": key,
                                "path": path,
                            }),
                        )
                    } else {
                        EXIT_OK
                    }
                }
                Err(err) => emit_error(
                    json_mode,
                    err.to_action_status().exit_code(),
                    "note_read_error",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
        NoteCommand::Append {
            target,
            text,
            quote,
            source_url,
            private,
            confirm_private_write,
        } => {
            let store = resolve_notes_store(config_dir, target.dir.as_deref());
            let key = match resolve_note_key(&target) {
                Ok(k) => k,
                Err((code, kind, msg)) => {
                    return emit_error(json_mode, code, kind, &msg, stdout, stderr);
                }
            };
            let ctx = if private {
                NoteAccessContext::local_owner_private(confirm_private_write)
            } else {
                NoteAccessContext::local_owner()
            };

            let write_res = match (text, quote) {
                (Some(t), None) => store.append_text(&ctx, &key, &t),
                (None, Some(q)) => {
                    let Some(src) = source_url.or_else(|| target.url.clone()) else {
                        return emit_error(
                            json_mode,
                            EXIT_INVALID_REQUEST,
                            "missing_source_url",
                            "--quote requires --source-url or --url",
                            stdout,
                            stderr,
                        );
                    };
                    store.append_selection(&ctx, &key, &q, &src)
                }
                (Some(_), Some(_)) => {
                    return emit_error(
                        json_mode,
                        EXIT_INVALID_REQUEST,
                        "conflicting_append_args",
                        "specify either --text or --quote, not both",
                        stdout,
                        stderr,
                    );
                }
                (None, None) => {
                    return emit_error(
                        json_mode,
                        EXIT_INVALID_REQUEST,
                        "missing_append_content",
                        "specify either --text <markdown> or --quote <selection>",
                        stdout,
                        stderr,
                    );
                }
            };

            match write_res {
                Ok(doc) => {
                    if json_mode {
                        write_json(stdout, &doc)
                    } else {
                        let _ = writeln!(stdout, "{}", doc.path.display());
                        EXIT_OK
                    }
                }
                Err(err) => emit_error(
                    json_mode,
                    err.to_action_status().exit_code(),
                    "note_append_error",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
        NoteCommand::List { dir } => {
            let store = resolve_notes_store(config_dir, dir.as_deref());
            let ctx = NoteAccessContext::local_owner();
            match store.list_notes(&ctx) {
                Ok(notes) => {
                    if json_mode {
                        write_json(stdout, &json!({ "dir": store.dir(), "notes": notes }))
                    } else {
                        for n in notes {
                            let hint = n.title_hint.as_deref().unwrap_or("");
                            let _ = writeln!(stdout, "{:<44} {}", n.file_name, hint);
                        }
                        EXIT_OK
                    }
                }
                Err(err) => emit_error(
                    json_mode,
                    err.to_action_status().exit_code(),
                    "note_list_error",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Read-Only Vault & Passkey Diagnostics (`setup vault`, `auth passkey-check`)
// ---------------------------------------------------------------------------

fn cmd_setup<W1: Write>(subcommand: SetupCommand, json_mode: bool, stdout: &mut W1) -> i32 {
    match subcommand {
        SetupCommand::Vault(args) => {
            let mut paths = VaultSetupPaths::system_default();
            if let Some(d) = args.omasium_hosts_dir {
                paths.omasium_native_hosts_dir = d;
            }
            if let Some(d) = args.system_hosts_dir {
                paths.system_native_hosts_dir = d;
            }
            if let Some(d) = args.chromium_hosts_dir {
                paths.chromium_native_hosts_dir = d;
            }
            if args.no_chromium_hosts {
                paths.read_chromium_native_hosts = false;
            }
            if let Some(p) = args.onepassword_allowlist {
                paths.onepassword_allowlist_path = p;
            }
            let report = inspect_vault_setup(&paths);
            if json_mode {
                write_json(stdout, &report)
            } else {
                let _ = write!(stdout, "{}", report.format_human());
                EXIT_OK
            }
        }
    }
}

fn cmd_auth<W1: Write>(subcommand: AuthCommand, json_mode: bool, stdout: &mut W1) -> i32 {
    match subcommand {
        AuthCommand::PasskeyCheck(args) => {
            let mut paths = PasskeyCheckPaths::system_default();
            if let Some(d) = args.profiles_dir {
                paths.profiles_dir = d;
            }
            if let Some(d) = args.dev_dir {
                paths.dev_dir = d;
            }
            if let Some(d) = args.sys_hidraw_dir {
                paths.sys_hidraw_dir = d;
            }
            if let Some(d) = args.sys_bluetooth_dir {
                paths.sys_bluetooth_dir = d;
            }
            if let Some(p) = args.dbus_socket {
                paths.dbus_system_socket = p;
            }
            if let Some(d) = args.proc_dir {
                paths.proc_dir = d;
            }
            let report = inspect_passkey_environment(&paths);
            if json_mode {
                write_json(stdout, &report)
            } else {
                let _ = write!(stdout, "{}", report.format_human());
                EXIT_OK
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 7. Sandboxed Lua 5.4 Workflows (`run`) & CRDT Multi-Device Sync (`sync`)
// ---------------------------------------------------------------------------

fn cmd_run<W1: Write, W2: Write>(
    config_dir: &Path,
    args: RunArgs,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let workflows_dir = config_dir.join("workflows");
    if args.list {
        match omasium_automation::discover_workflows(&workflows_dir) {
            Ok(entries) => {
                if json_mode {
                    return write_json(stdout, &entries);
                }
                if entries.is_empty() {
                    let _ = writeln!(stdout, "No workflows found in {}", workflows_dir.display());
                } else {
                    for entry in entries {
                        let _ = writeln!(
                            stdout,
                            "{:<24} {} ({})",
                            entry.id,
                            entry.summary,
                            entry.path.display()
                        );
                    }
                }
                return EXIT_OK;
            }
            Err(err) => {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "workflow_discovery_failed",
                    &err.to_string(),
                    stdout,
                    stderr,
                );
            }
        }
    }

    let Some(script_arg) = args.script else {
        return emit_error(
            json_mode,
            EXIT_INVALID_REQUEST,
            "missing_script",
            "provide a workflow file path, '-' for stdin, workflow name, or --list",
            stdout,
            stderr,
        );
    };

    let mut action_args = json!({ "timeout_ms": args.timeout_ms });
    if script_arg == "-" {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            return emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "stdin_read_failed",
                &err.to_string(),
                stdout,
                stderr,
            );
        }
        action_args["script"] = Value::String(buf);
    } else if Path::new(&script_arg).is_file() {
        match fs::read_to_string(&script_arg) {
            Ok(src) => action_args["script"] = Value::String(src),
            Err(err) => {
                return emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "script_read_failed",
                    &err.to_string(),
                    stdout,
                    stderr,
                );
            }
        }
    } else {
        action_args["workflow"] = Value::String(script_arg);
    }

    let call = CallArgs {
        action: "workflow.run".to_owned(),
        socket: args.socket,
        token: args.token,
        auth_kind: Some(AuthKindArg::Owner),
        client_id: "omasium-ctl".to_owned(),
        args: action_args.to_string(),
        request_id: None,
        window: None,
        tab: args.tab.clone(),
        workspace: None,
        profile: None,
        folder: None,
        pin: None,
        split_pair: None,
        batch: None,
        host: None,
        document: None,
        session: None,
        focused: args.tab.is_none(),
        dry_run: false,
        request_approval: false,
        timeout_ms: Some(args.timeout_ms.saturating_add(2_000)),
    };
    cmd_call(call, json_mode, stdout, stderr)
}

fn owner_call(
    action: &str,
    args_json: Value,
    socket: Option<PathBuf>,
    token: Option<String>,
) -> CallArgs {
    CallArgs {
        action: action.to_owned(),
        socket,
        token,
        auth_kind: Some(AuthKindArg::Owner),
        client_id: "omasium-ctl".to_owned(),
        args: args_json.to_string(),
        request_id: None,
        window: None,
        tab: None,
        workspace: None,
        profile: None,
        folder: None,
        pin: None,
        split_pair: None,
        batch: None,
        host: None,
        document: None,
        session: None,
        focused: false,
        dry_run: false,
        request_approval: false,
        timeout_ms: Some(10_000),
    }
}

fn cmd_sync<W1: Write, W2: Write>(
    config_dir: &Path,
    subcommand: SyncCommand,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    match subcommand {
        SyncCommand::Status { socket, token } => {
            let sock_path = socket
                .clone()
                .or_else(|| std::env::var_os("OMASIUM_SOCKET").map(PathBuf::from))
                .unwrap_or_else(default_socket_path);
            if sock_path.exists() {
                cmd_call(
                    owner_call("sync.status", json!({}), socket, token),
                    json_mode,
                    stdout,
                    stderr,
                )
            } else {
                // Offline status fallback reading local config + sync shard directory cleanly.
                let mut mgr = ConfigManager::new(config_dir.to_path_buf());
                let _ = mgr.load_initial();
                let sync_cfg = mgr.config().sync.clone();
                let default_dir = std::env::var_os("XDG_DATA_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .filter(|v| !v.is_empty())
                            .map(|h| PathBuf::from(h).join(".local/share"))
                    })
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("omasium/sync");
                let raw_folder = sync_cfg.folder.path.trim();
                let folder = if raw_folder.is_empty() {
                    default_dir
                } else if let Some(stripped) = raw_folder.strip_prefix("~/")
                    && let Some(home) = std::env::var_os("HOME")
                {
                    PathBuf::from(home).join(stripped)
                } else {
                    PathBuf::from(raw_folder)
                };
                let shards = fs::read_dir(folder.join("devices"))
                    .ok()
                    .map(|rd| {
                        rd.filter_map(Result::ok)
                            .filter(|e| {
                                e.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
                            })
                            .count()
                    })
                    .unwrap_or(0);
                let payload = json!({
                    "offline": true,
                    "mode": format!("{:?}", sync_cfg.mode).to_ascii_lowercase(),
                    "folder_path": folder.display().to_string(),
                    "device_shards": shards,
                    "schema_version": omasium_sync::SYNC_SCHEMA_VERSION,
                });
                if json_mode {
                    write_json(stdout, &payload)
                } else {
                    let _ = writeln!(
                        stdout,
                        "Sync (offline): mode={:?}, folder={}, shards={shards}",
                        sync_cfg.mode,
                        folder.display()
                    );
                    EXIT_OK
                }
            }
        }
        SyncCommand::Now { socket, token } => cmd_call(
            owner_call("sync.now", json!({}), socket, token),
            json_mode,
            stdout,
            stderr,
        ),
        SyncCommand::Export {
            path,
            passphrase,
            socket,
            token,
        } => {
            let mut body = json!({ "path": path.display().to_string() });
            if let Some(p) = passphrase {
                body["passphrase"] = Value::String(p);
            }
            cmd_call(
                owner_call("sync.export", body, socket, token),
                json_mode,
                stdout,
                stderr,
            )
        }
        SyncCommand::Import {
            path,
            passphrase,
            socket,
            token,
        } => {
            let mut body = json!({ "path": path.display().to_string() });
            if let Some(p) = passphrase {
                body["passphrase"] = Value::String(p);
            }
            cmd_call(
                owner_call("sync.import", body, socket, token),
                json_mode,
                stdout,
                stderr,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Declarative Site Routing CLI (`route test|list|add|remove`)
// ---------------------------------------------------------------------------

fn cmd_route<W1: Write, W2: Write>(
    config_dir: &Path,
    subcommand: RouteCommand,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let mut cfg_mgr = ConfigManager::new(config_dir.to_path_buf());
    let _ = cfg_mgr.load_initial();
    let cfg = cfg_mgr.config().clone();
    let mut toml_store = omasium_routing::RoutingTomlStore::new(config_dir.join("routing.toml"));

    match subcommand {
        RouteCommand::Test { url, source_app } => {
            let stored = toml_store.load_rules().unwrap_or_default();
            let engine = omasium_routing::RoutingEngine::new(cfg.clone(), stored);
            let mut req = omasium_routing::ExternalLinkRequest::new(url);
            if let Some(app) = source_app {
                req = req.with_source_app(app);
            }
            let ctx = omasium_routing::RoutingContext::default();
            match engine.evaluate_external_link(&req, &ctx) {
                Ok(expl) => {
                    if json_mode {
                        write_json(stdout, &expl)
                    } else {
                        let _ = writeln!(stdout, "Decision: {:?}", expl.decision);
                        EXIT_OK
                    }
                }
                Err(err) => emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "route_test_failed",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
        RouteCommand::List => {
            let stored = toml_store.load_rules().unwrap_or_default();
            let engine = omasium_routing::RoutingEngine::new(cfg.clone(), stored);
            let rules = engine.effective_rules();
            if json_mode {
                write_json(stdout, &rules)
            } else if rules.is_empty() {
                let _ = writeln!(stdout, "No site-routing rules configured.");
                EXIT_OK
            } else {
                for r in rules {
                    let _ = writeln!(
                        stdout,
                        "{:<24} host={:<24} -> workspace={}",
                        format!("{:?}", r.source),
                        r.rule.host.as_deref().unwrap_or("*"),
                        r.rule.workspace,
                    );
                }
                EXIT_OK
            }
        }
        RouteCommand::Add {
            host,
            workspace,
            profile,
            path,
        } => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let rule = omasium_config::RoutingRuleConfig {
                host: Some(host),
                path,
                source_app: None,
                scheme: None,
                workspace,
                profile,
                focus: None,
            };
            match toml_store.add_rule(rule, now_ms) {
                Ok(saved) => {
                    if json_mode {
                        write_json(stdout, &saved)
                    } else {
                        let _ = writeln!(
                            stdout,
                            "Saved routing rule {} -> workspace '{}'",
                            saved.id, saved.workspace
                        );
                        EXIT_OK
                    }
                }
                Err(err) => emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "route_add_failed",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
        RouteCommand::Remove { id } => match toml_store.remove_rule(&id) {
            Ok(removed) => {
                if json_mode {
                    write_json(stdout, &json!({ "id": id, "removed": removed }))
                } else {
                    let _ = writeln!(
                        stdout,
                        "{}",
                        if removed {
                            format!("Removed routing rule {id}")
                        } else {
                            format!("No routing rule found with id {id}")
                        }
                    );
                    EXIT_OK
                }
            }
            Err(err) => emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "route_remove_failed",
                &err.to_string(),
                stdout,
                stderr,
            ),
        },
    }
}

//! Explicit, reversible user-level desktop actions. No changes on startup.
use super::*;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command as Process;

#[derive(Debug, Subcommand)]
pub enum DesktopCommand {
    /// Show the current HTTP and HTTPS handlers.
    Status,
    /// Save both handlers, then select the installed omasium.desktop.
    SetDefault,
    /// Undo set-default without overwriting subsequent user changes.
    RestoreDefault,
    /// Create a per-user launcher entry. The profile must already exist.
    InstallApp {
        id: String,
        name: String,
        url: String,
        #[arg(long, default_value = "Main")]
        profile: String,
    },
    /// Remove only a launcher entry created by install-app.
    RemoveApp { id: String },
    /// List eligible tabs from an opt-in running browser.
    Tabs,
    /// Search eligible tabs in the Omarchy menu without caching an index.
    Pick,
    /// Activate a listed tab in its original window.
    Focus { window: String, tab: String },
}

const SCHEMES: [&str; 2] = ["x-scheme-handler/http", "x-scheme-handler/https"];
const DESKTOP: &str = "omasium.desktop";
const MARKER: &str = "[Desktop Entry]\nX-Omasium-WebApp=true\n";

fn xdg(args: &[&str]) -> io::Result<String> {
    let output = Process::new("xdg-mime").args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "xdg-mime failed for {}",
            args.last().unwrap_or(&"handler")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn current() -> io::Result<[String; 2]> {
    Ok([
        xdg(&["query", "default", SCHEMES[0]])?,
        xdg(&["query", "default", SCHEMES[1]])?,
    ])
}

fn set_handler(scheme: &str, handler: &str) -> io::Result<()> {
    if !handler.ends_with(".desktop")
        || handler.starts_with('-')
        || handler.contains('/')
        || handler.chars().any(char::is_control)
    {
        return Err(io::Error::other("No restorable desktop handler"));
    }
    xdg(&["default", handler, scheme])?;
    if xdg(&["query", "default", scheme])? != handler {
        return Err(io::Error::other(
            "Desktop did not confirm the browser change",
        ));
    }
    Ok(())
}

fn write_new(path: &Path, content: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn restore(backup: &Path) -> io::Result<()> {
    let saved: [String; 2] = serde_json::from_slice(&fs::read(backup)?)?;
    for ((scheme, actual), old) in SCHEMES.into_iter().zip(current()?).zip(saved) {
        if actual == DESKTOP && actual != old {
            set_handler(scheme, &old)?;
        }
    }
    fs::remove_file(backup)
}

fn app_path(id: &str) -> io::Result<PathBuf> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(io::Error::other(
            "Use a short alphanumeric app ID with optional dashes",
        ));
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|p| p.join(".local/share")))
        .ok_or_else(|| io::Error::other("No user data directory"))?;
    Ok(base
        .join("applications")
        .join(format!("omasium-app-{id}.desktop")))
}

fn app_entry(name: &str, url: &str, profile: &str) -> io::Result<String> {
    if [name, url, profile].iter().any(|s| {
        s.trim().is_empty() || s.chars().any(char::is_control) || s.contains(['"', '\\', '$', '`'])
    }) || !(url.starts_with("https://") || url.starts_with("http://"))
        || url.chars().any(char::is_whitespace)
        || url.split_once("://").is_none_or(|(_, r)| {
            r.split(['/', '?', '#'])
                .next()
                .is_none_or(|h| h.is_empty() || h.contains('@'))
        })
    {
        return Err(io::Error::other("Invalid app name, profile or web address"));
    }
    let url = url.replace('%', "%%");
    let profile = profile.replace('%', "%%");
    Ok(format!(
        "{MARKER}Type=Application\nName={name}\nExec=omasium \"--app={url}\" \"--profile={profile}\"\nIcon=omasium\nTerminal=false\nCategories=Network;\n"
    ))
}

fn local(dir: &Path, command: DesktopCommand) -> io::Result<Value> {
    let backup = dir.join("previous-http-handlers.json");
    match command {
        DesktopCommand::Status => {}
        DesktopCommand::SetDefault => {
            let saved = current()?;
            if saved.iter().any(|s| {
                !s.ends_with(".desktop")
                    || s.starts_with('-')
                    || s.contains('/')
                    || s.chars().any(char::is_control)
            }) {
                return Err(io::Error::other(
                    "Both HTTP handlers must be restorable before switching",
                ));
            }
            if saved.iter().any(|v| v != DESKTOP) {
                write_new(&backup, &serde_json::to_string(&saved)?)?;
                for scheme in SCHEMES {
                    if let Err(err) = set_handler(scheme, DESKTOP) {
                        restore(&backup)?;
                        return Err(err);
                    }
                }
            }
        }
        DesktopCommand::RestoreDefault => restore(&backup)?,
        DesktopCommand::InstallApp {
            id,
            name,
            url,
            profile,
        } => {
            let path = app_path(&id)?;
            write_new(&path, &app_entry(&name, &url, &profile)?)?;
            return Ok(json!({"installed":path}));
        }
        DesktopCommand::RemoveApp { id } => {
            let path = app_path(&id)?;
            if !fs::read_to_string(&path)?.starts_with(MARKER) {
                return Err(io::Error::other("Unrecognized desktop entry"));
            }
            fs::remove_file(&path)?;
            return Ok(json!({"removed":path}));
        }
        DesktopCommand::Pick | DesktopCommand::Focus { .. } | DesktopCommand::Tabs => {
            unreachable!()
        }
    }
    let [http, https] = current()?;
    Ok(json!({"http":http,"https":https,"can_restore":backup.is_file()}))
}

fn option_label(entry: &Value, index: usize) -> String {
    let field = |key: &str| {
        entry[key]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(140)
            .collect::<String>()
    };
    // Index local to this menu uniquely identifies even duplicate titles and
    // origins. Only the matching snapshot row can supply the actual IDs.
    let mut parts = vec![(index + 1).to_string()];
    parts.extend(
        ["title", "origin", "profile", "workspace"]
            .map(field)
            .into_iter()
            .filter(|s| !s.is_empty()),
    );
    parts.join(" · ")
}

fn pick_tab(data: &[u8]) -> io::Result<Option<DesktopCommand>> {
    let report: Value = serde_json::from_slice(data)?;
    let entries = report
        .pointer("/result/entries")
        .and_then(Value::as_array)
        .ok_or_else(|| io::Error::other("Missing launcher results"))?;
    if entries.is_empty() {
        return Err(io::Error::other("No eligible tabs are open"));
    }
    let options: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(i, row)| option_label(row, i))
        .collect();
    let mut menu = Process::new("omarchy-menu-select")
        .args(["Omasium tabs", "--", "--width", "740", "--maxheight", "560"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let sent = menu
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(format!("{}\n", options.join("\n")).as_bytes());
    let response = menu.wait_with_output()?;
    sent?;
    if response.status.code() == Some(1) {
        return Ok(None);
    }
    if !response.status.success() {
        return Err(io::Error::other("Omarchy tab picker failed"));
    }
    let selected = String::from_utf8_lossy(&response.stdout);
    let row = options
        .iter()
        .position(|label| label == selected.trim_end_matches(['\r', '\n']))
        .and_then(|i| entries.get(i))
        .ok_or_else(|| io::Error::other("Unknown tab selection"))?;
    let id = |key: &str| {
        row[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("Missing focus target"))
    };
    Ok(Some(DesktopCommand::Focus {
        window: id("window_id")?,
        tab: id("tab_id")?,
    }))
}

pub fn execute<W1: Write, W2: Write>(
    dir: &Path,
    command: DesktopCommand,
    json_mode: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    match command {
        DesktopCommand::Pick => {
            let mut rows = Vec::new();
            let status = cmd_call(
                owner_call("launcher.list", json!({}), None, None),
                true,
                &mut rows,
                stderr,
            );
            if status != EXIT_OK {
                let _ = if json_mode {
                    stdout.write_all(&rows)
                } else {
                    stderr.write_all(&rows)
                };
                return status;
            }
            match pick_tab(&rows) {
                Ok(Some(focus)) => execute(dir, focus, json_mode, stdout, stderr),
                Ok(None) => write_json(stdout, &json!({"canceled":true})),
                Err(err) => emit_error(
                    json_mode,
                    EXIT_INVALID_REQUEST,
                    "picker_failed",
                    &err.to_string(),
                    stdout,
                    stderr,
                ),
            }
        }
        DesktopCommand::Tabs => cmd_call(
            owner_call("launcher.list", json!({}), None, None),
            json_mode,
            stdout,
            stderr,
        ),
        DesktopCommand::Focus { window, tab } => {
            let mut call = owner_call("launcher.focus", json!({}), None, None);
            call.window = Some(window);
            call.tab = Some(tab);
            cmd_call(call, json_mode, stdout, stderr)
        }
        other => match local(dir, other) {
            Ok(value) => write_json(stdout, &value),
            Err(err) => emit_error(
                json_mode,
                EXIT_INVALID_REQUEST,
                "desktop_error",
                &err.to_string(),
                stdout,
                stderr,
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picker_is_single_line_and_distinguishes_duplicate_titles() {
        let row = json!({"title":"Doc\nA\tB","origin":"https://example.org","profile":"Main","workspace":"Inbox","tab_id":"secret-id"});
        assert_eq!(
            option_label(&row, 0),
            "1 · Doc A B · https://example.org · Main · Inbox"
        );
        assert_ne!(option_label(&row, 0), option_label(&row, 1));
    }

    #[test]
    fn launcher_quotes_arguments_and_refuses_malformed_input() {
        let entry = app_entry(
            "Example",
            "https://example.org/a%20b?x=1&b=2",
            "Work profile",
        )
        .unwrap();
        assert!(
            entry.contains(
                "\"--app=https://example.org/a%%20b?x=1&b=2\" \"--profile=Work profile\""
            )
        );
        assert!(app_entry("Example\nExec=other", "https://example.org", "Main").is_err());
        assert!(app_entry("Example", "file:///tmp/test", "Main").is_err());
        assert!(app_entry("Example", "https://user@example.org", "Main").is_err());
        assert!(app_path("../bad").is_err());
    }
}

//! Desktop actions target the app, never the focused pane or a standalone ADM session.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf, time::Duration};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Pane ID (defaults to HERDR_DESKTOP when not specified).
    #[arg(long, global = true)]
    pane: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Create a private desktop in the selected space, and return its creator grant.
    Open {
        #[arg(long, default_value = "tab", value_parser = ["tab", "right", "down"])]
        place: String,
        /// Target space ID; defaults to the active space.
        #[arg(long)]
        space: Option<String>,
        /// Initial width in pixels.
        #[arg(long, requires = "height")]
        width: Option<u16>,
        /// Initial height in pixels.
        #[arg(long, requires = "width")]
        height: Option<u16>,
    },
    /// List desktop panes without revealing grants or runtime addresses.
    #[command(alias = "ls")]
    List,
    /// Read session status and capabilities (observe grant).
    Info,
    /// Request a grant from the person using the app.
    Attach {
        #[arg(long, default_value = "observe", value_parser = ["observe", "control"])]
        mode: String,
        /// Name shown in the approval prompt.
        #[arg(long)]
        agent: String,
    },
    /// Revoke this grant and release its held input.
    Detach,
    /// Destroy the workspace, including its private files, and close the pane.
    Close {
        /// Confirm deletion of all private session files.
        #[arg(long)]
        confirm: bool,
    },
    /// Launch an app with literal arguments (not a shell command); returns its launch PID.
    Exec {
        /// Absolute working directory on the desktop host.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Executable followed by its arguments.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
    /// Capture a workspace (or window) as a PNG; output defaults to JSON with PNG data.
    Screenshot {
        /// Save the PNG to this local path.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Capture only this window ID.
        #[arg(long)]
        window: Option<u64>,
    },
    /// Resize the workspace display (pixels).
    Resize {
        /// Display width in pixels.
        width: u16,
        /// Display height in pixels.
        height: u16,
    },
    /// Input: move, click, drag, button, scroll, key, keyState, type, release.
    Input {
        /// Input operation, e.g. click.
        action: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    /// Read/write/clear the workspace's private text clipboard.
    Clipboard {
        /// One of read, write or clear.
        action: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    /// Window management: list, focus, maximize, minimize, fullscreen, close, move, resize, wait.
    Window {
        /// Window operation, e.g. list or focus.
        action: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    /// Snapshot the workspace accessibility tree.
    Snapshot {
        #[arg(default_value = "{}")]
        params: String,
    },
    /// Act on an accessibility element: inspect, click, fill.
    Ax {
        /// One of inspect, click or fill.
        action: String,
        #[arg(default_value = "{}")]
        params: String,
    },
}

fn object(params: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(params).map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("params must be a JSON object".into());
    }
    Ok(value)
}

fn request(args: &Args, fallback: Option<&str>, token: Option<&str>) -> Result<Value, String> {
    let mut req = match &args.action {
        Action::Open { place, space, width, height } => {
            json!({"op":"open", "place":place, "space":space, "width":width, "height":height})
        }
        Action::List => return Ok(json!({"op":"list"})),
        Action::Info => json!({"op":"info"}),
        Action::Attach { mode, agent } => json!({"op":"attach", "mode":mode, "agent":agent}),
        Action::Detach => json!({"op":"detach"}),
        Action::Close { confirm: true } => json!({"op":"close", "confirm":true}),
        Action::Close { confirm: false } => return Err("close destroys private workspace files; pass --confirm".into()),
        Action::Exec { cwd, argv } => {
            if cwd.as_ref().is_some_and(|path| !path.is_absolute()) {
                return Err("--cwd must be an absolute path on the owning machine".into());
            }
            json!({"op":"exec", "params":{"cwd":cwd,"argv":argv}})
        }
        Action::Screenshot { window, .. } => json!({"op":"screenshot", "params":{"window":window}}),
        Action::Resize { width, height } => json!({"op":"resize", "params":{"width":width,"height":height}}),
        Action::Input { action, params } => json!({"op":format!("input.{action}"),"params":object(params)?}),
        Action::Clipboard { action, params } => json!({"op":format!("clipboard.{action}"),"params":object(params)?}),
        Action::Window { action, params } => json!({"op":format!("window.{action}"),"params":object(params)?}),
        Action::Snapshot { params } => json!({"op":"ax.snapshot", "params":object(params)?}),
        Action::Ax { action, params } => json!({"op":format!("ax.{action}"),"params":object(params)?}),
    };
    let pane = args.pane.as_deref();
    if matches!(args.action, Action::Open { .. }) {
        if let Some(pane) = pane {
            req["pane"] = json!(pane);
        }
        return Ok(req);
    }
    req["pane"] = json!(pane.or(fallback).filter(|s| !s.is_empty()).ok_or("specify --pane or HERDR_DESKTOP")?);
    if !matches!(args.action, Action::Attach { .. }) {
        req["token"] = json!(token.filter(|s| !s.is_empty()).ok_or("set HERDR_DESKTOP_TOKEN to your approved grant")?);
    }
    Ok(req)
}

pub(super) fn run(args: Args) -> Result<(), String> {
    let target = std::env::var("HERDR_DESKTOP").ok();
    let token = std::env::var("HERDR_DESKTOP_TOKEN").ok();
    let req = request(&args, target.as_deref(), token.as_deref())?;
    let mut result = super::browser::app_call(&json!({"desktop":req}), Duration::from_secs(90))?;
    if let Some(error) = result.get("error") {
        let reason = error.as_str().unwrap_or("desktop operation failed");
        return Err(match token {
            Some(token) if !token.is_empty() => reason.replace(&token, "[redacted]"),
            _ => reason.into(),
        });
    }
    if let Action::Screenshot { output: Some(path), .. } = args.action {
        let png = STANDARD
            .decode(result["data"].as_str().ok_or("missing screenshot data")?)
            .map_err(|_| "invalid screenshot encoding")?;
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("expected a PNG screenshot".into());
        }
        crate::platform::private_file(&path)
            .and_then(|mut file| file.write_all(&png))
            .map_err(|err| err.to_string())?;
        result = json!({"path":path,"bytes":png.len()});
    }
    writeln!(std::io::stdout(), "{result}").map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        desktop: Args,
    }

    #[test]
    fn preserves_argv_and_never_uses_a_focused_target() {
        let args = Cli::try_parse_from([
            "desktop",
            "exec",
            "--cwd",
            if cfg!(windows) { "C:\\project" } else { "/project" },
            "--",
            "app",
            "--pane",
            "a b",
            "$HOME",
        ])
        .unwrap()
        .desktop;
        assert!(request(&args, None, Some("grant")).is_err());
        assert!(request(&args, Some("p1"), None).is_err());
        let params = request(&args, Some("p1"), Some("grant")).unwrap();
        assert_eq!(params["params"]["argv"], json!(["app", "--pane", "a b", "$HOME"]));
        assert_eq!(params["pane"], "p1");
    }

    #[test]
    fn attaching_does_not_forward_an_inherited_grant() {
        let args = Cli::try_parse_from(["desktop", "attach", "--agent", "reviewer"]).unwrap().desktop;
        let params = request(&args, Some("p1"), Some("grant")).unwrap();
        assert_eq!(params["mode"], "observe");
        assert!(params.get("token").is_none());
    }
}

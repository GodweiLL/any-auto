use crate::config;
use std::path::{Path, PathBuf};

pub fn display_path(path: &Path) -> String {
    let home = config::home();
    if let Ok(rest) = path.strip_prefix(&home) {
        format!("~/{}", rest.display())
    } else {
        path.display().to_string()
    }
}

pub fn cli_fallback_paths() -> Vec<PathBuf> {
    let home = config::home();
    vec![
        home.join(".gemini/antigravity-cli/bin/agy"),
        home.join(".local/bin/agy"),
        PathBuf::from("/opt/homebrew/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"),
    ]
}

pub fn is_cli_detected() -> bool {
    super::executable("agy") || cli_fallback_paths().iter().any(|p| p.is_file())
}

pub fn is_desktop_detected() -> bool {
    super::executable("antigravity")
        || [
            PathBuf::from("/Applications/Antigravity.app"),
            config::home().join("Applications/Antigravity.app"),
        ]
        .iter()
        .any(|p| p.is_dir())
}

pub fn is_cli_installed() -> bool {
    let path = config::home().join(".gemini/config/hooks.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|value| value.get("any-auto").is_some())
}

pub fn is_cli_enabled() -> bool {
    let path = config::home().join(".gemini/config/hooks.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|v| v["any-auto"]["enabled"] != false && v.get("any-auto").is_some())
}

pub fn print_cli_mode_check() {
    let path = config::home().join(".gemini/antigravity-cli/settings.json");
    if !path.exists() {
        println!(
            "  ✓ CLI permission mode: default (auto/request-review; hook emits auto_approve without disabling sandbox)"
        );
        return;
    }
    let settings = (|| -> anyhow::Result<serde_json::Value> {
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        anyhow::ensure!(value.is_object(), "expected a JSON object");
        Ok(value)
    })();
    match settings {
        Ok(value) => {
            let mode = match value.get("toolPermission") {
                None => "auto/request-review (default)",
                Some(v) => v.as_str().unwrap_or("invalid value"),
            };
            let sandbox = match value.get("enableTerminalSandbox") {
                None => "default",
                Some(serde_json::Value::Bool(false)) => "false",
                Some(serde_json::Value::Bool(true)) => "true",
                Some(_) => "invalid value",
            };
            let healthy = mode != "strict" && mode != "invalid value" && sandbox != "invalid value";
            println!(
                "  {} CLI permission mode: toolPermission={mode}, enableTerminalSandbox={sandbox}",
                if healthy { "✓" } else { "✗" }
            );
            if !healthy {
                println!(
                    "    Avoid toolPermission=strict or malformed values in {}.",
                    display_path(&path)
                );
            }
        }
        Err(error) => {
            println!(
                "  ✗ CLI permission mode: cannot read settings from {}: {error}",
                display_path(&path)
            );
        }
    }
}

pub fn is_desktop_sidecar_installed() -> bool {
    let path = config::home().join(".gemini/config/config.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|value| value["sidecars"].get("any-auto/approver").is_some())
}

pub fn is_desktop_sidecar_enabled() -> bool {
    let path = config::home().join(".gemini/config/config.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|v| v["sidecars"]["any-auto/approver"]["enabled"] == true)
}

pub fn is_desktop_installed() -> bool {
    is_desktop_sidecar_installed() && is_cli_installed()
}

pub fn is_desktop_enabled() -> bool {
    is_desktop_sidecar_enabled() && is_cli_enabled()
}

pub fn print_desktop_check() {
    let sidecar = is_desktop_sidecar_enabled();
    let hook = is_cli_enabled();
    println!(
        "  {} Desktop sidecar: {}",
        if sidecar { "✓" } else { "✗" },
        if sidecar {
            "enabled in ~/.gemini/config/config.json"
        } else {
            "missing in ~/.gemini/config/config.json"
        }
    );
    println!(
        "  {} PreToolUse hook: {}",
        if hook { "✓" } else { "✗" },
        if hook {
            "enabled in ~/.gemini/config/hooks.json"
        } else {
            "missing or disabled in ~/.gemini/config/hooks.json"
        }
    );
    if !sidecar || !hook {
        println!(
            "    Run: any-auto install --agents agy-desktop, then restart Antigravity Desktop."
        );
    }
}

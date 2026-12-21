//! The nixflix module on disk: show each service's block, open it in `$EDITOR`, diff, rebuild.
//!
//! The TUI never writes the file itself. Edits happen in the editor; the diff is `git diff`;
//! the rebuild is `nixos-rebuild` run in the real terminal so sudo can prompt.

use std::{path::Path, sync::LazyLock};

use regex::Regex;
use tokio::process::Command;

use crate::{model::Section, services::ServiceId, telemetry::current_trace_id};

static SECRET_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(\s*[\w."-]*(password|passwd|token|secret|api_?key|nzb_key)[\w."-]*\s*=\s*)("[^"]*"|'[^']*')(.*)$"#).unwrap()
});

/// Mask string literals assigned to secret-looking attributes. `_secret = path` lines stay.
pub fn mask(line: &str) -> String {
    match SECRET_LINE.captures(line) {
        Some(c) => format!("{}\"<masked by arrtui>\"{}", &c[1], &c[4]),
        None => line.to_string(),
    }
}

/// 1-based line of `<name> = {` (allowing a dotted prefix like `usenetClients.sabnzbd`).
pub fn find_attr_line(content: &str, id: ServiceId) -> Option<usize> {
    let re = Regex::new(&format!(r"^\s*(?:[\w-]+\.)*{}\s*=\s*\{{", regex::escape(id.name()))).ok()?;
    content.lines().position(|l| re.is_match(l)).map(|i| i + 1)
}

/// The attribute block starting at `start` (1-based), up to its matching closing brace.
/// Brace counting ignores braces inside double-quoted strings.
pub fn block_at(content: &str, start: usize) -> Vec<(usize, String)> {
    let mut depth = 0i32;
    let mut out = Vec::new();
    for (i, line) in content.lines().enumerate().skip(start - 1) {
        let mut in_str = false;
        let mut prev = '\0';
        for ch in line.chars() {
            match ch {
                '"' if prev != '\\' => in_str = !in_str,
                '#' if !in_str => break,
                '{' if !in_str => depth += 1,
                '}' if !in_str => depth -= 1,
                _ => {}
            }
            prev = ch;
        }
        out.push((i + 1, line.to_string()));
        if depth <= 0 {
            break;
        }
    }
    out
}

#[tracing::instrument(skip(module), fields(module = %module.display()))]
pub fn module_section(module: &Path, id: ServiceId) -> Section {
    let title = format!("Nix: {} ({})", module.display(), id.name());
    let content = match std::fs::read_to_string(module) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "nix module unreadable");
            return Section::kv(title, vec![("error", e.to_string())]);
        }
    };
    let Some(line) = find_attr_line(&content, id) else {
        tracing::debug!("no attribute block for service in module");
        return Section::kv(title, vec![("note", format!("no `{} = {{` block in this file", id.name()))]);
    };
    let mut s = Section::new(title, &["line", "text"]);
    for (n, l) in block_at(&content, line) {
        s.row(vec![n.to_string(), mask(&l)]);
    }
    s
}

async fn capture(cmd: &mut Command) -> Result<String, String> {
    if let Some(t) = current_trace_id() {
        cmd.env("ARRTUI_TRACE_ID", t);
    }
    let out = cmd.kill_on_drop(true).output().await.map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("{}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git status --short` and `git diff` for the flake repo, as lines.
#[tracing::instrument(fields(peer = "git", flake_dir = %flake_dir.display()), err(Display))]
pub async fn diff(flake_dir: &Path) -> Result<Vec<String>, String> {
    let status = capture(Command::new("git").arg("-C").arg(flake_dir).args(["status", "--short"])).await?;
    let diff = capture(Command::new("git").arg("-C").arg(flake_dir).args(["diff", "--no-color"])).await?;
    let mut lines = vec![format!("$ git -C {} status --short", flake_dir.display())];
    lines.extend(status.lines().map(str::to_string));
    lines.push(String::new());
    lines.push(format!("$ git -C {} diff", flake_dir.display()));
    lines.extend(diff.lines().map(mask));
    tracing::debug!(lines = lines.len(), changed_files = status.lines().count(), "diff collected");
    Ok(lines)
}

/// Something that needs the real terminal: the TUI suspends, runs it, then resumes.
#[derive(Debug, Clone)]
pub enum External {
    Edit { file: std::path::PathBuf, line: Option<usize> },
    Rebuild { flake_dir: std::path::PathBuf, host: String, action: &'static str },
}

impl External {
    pub fn describe(&self) -> String {
        match self {
            External::Edit { file, line } => format!("edit {} at line {:?}", file.display(), line),
            External::Rebuild { flake_dir, host, action } => {
                format!("nixos-rebuild {action} --flake {}#{host}", flake_dir.display())
            }
        }
    }
}

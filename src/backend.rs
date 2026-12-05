//! Corten backend access: every mutation is a `corten` CLI call, so
//! the backend's bookkeeping (content hashes, sync log, validation)
//! is applied exactly as if the user had run the command themselves.

use std::path::PathBuf;
use std::process::Command;

pub fn corten_bin() -> PathBuf {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let candidate = PathBuf::from(dir).join("corten");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let brew = PathBuf::from("/home/linuxbrew/.linuxbrew/bin/corten");
    if brew.is_file() {
        return brew;
    }
    PathBuf::from("corten")
}

fn run(args: &[&str]) -> Result<String, String> {
    let output = Command::new(corten_bin())
        .args(args)
        .output()
        .map_err(|e| format!("failed to run corten: {}", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Err(if msg.is_empty() {
            format!("corten {} failed", args.join(" "))
        } else {
            msg
        })
    }
}

pub fn tag_file(file_path: &str, tag: &str) -> Result<(), String> {
    run(&["tag", file_path, tag]).map(|_| ())
}

pub fn untag_file(file_path: &str, tag: &str) -> Result<(), String> {
    run(&["untag", file_path, tag]).map(|_| ())
}

pub fn new_tag(name: &str, description: &str) -> Result<(), String> {
    run(&["new-tag", name, description]).map(|_| ())
}

pub fn delete_tag(name: &str) -> Result<(), String> {
    run(&["delete-tag", name, "--force"]).map(|_| ())
}

/// Boolean tag query through the backend's own query engine
/// (`work and not archived`). Returns matching file paths.
pub fn query_files(query: &str) -> Result<Vec<String>, String> {
    let out = run(&["files", query])?;
    let mut files = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("No files")
            || line.starts_with("Listing")
            || line.starts_with("corten ")
            || line.contains("starting up")
        {
            continue;
        }
        files.push(line.to_string());
    }
    Ok(files)
}

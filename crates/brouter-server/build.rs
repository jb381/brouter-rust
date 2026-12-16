use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn run_git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn watch_git_refs() {
    let Some(head_rel) = run_git(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    let head_path = PathBuf::from(&head_rel);
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(contents) = fs::read_to_string(&head_path)
            && let Some(ref_name) = contents.trim().strip_prefix("ref: ")
            && let Some(ref_path) = run_git(&["rev-parse", "--git-path", ref_name])
            && PathBuf::from(&ref_path).exists()
        {
            println!("cargo:rerun-if-changed={ref_path}");
        }
    }
    if let Some(packed_refs) = run_git(&["rev-parse", "--git-path", "packed-refs"])
        && PathBuf::from(&packed_refs).exists()
    {
        println!("cargo:rerun-if-changed={packed_refs}");
    }
    if let Some(tags_dir) = run_git(&["rev-parse", "--git-path", "refs/tags"])
        && PathBuf::from(&tags_dir).exists()
    {
        println!("cargo:rerun-if-changed={tags_dir}");
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=BROUTER_VERSION");
    println!("cargo:rerun-if-env-changed=BROUTER_GIT_SHA");
    println!("cargo:rerun-if-env-changed=BROUTER_RELEASE_TAG");
    watch_git_refs();

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());

    let version = env::var("BROUTER_VERSION")
        .ok()
        .map(|s| {
            let trimmed = s.trim();
            trimmed.strip_prefix('v').unwrap_or(trimmed).to_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(pkg_version);

    let git_sha = env::var("BROUTER_GIT_SHA")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| run_git(&["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_default();

    let release_tag = env::var("BROUTER_RELEASE_TAG")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            run_git(&["describe", "--tags", "--exact-match", "HEAD"])
                .filter(|tag| tag.starts_with('v'))
        })
        .unwrap_or_default();

    let cli_version = if git_sha.is_empty() {
        version.clone()
    } else {
        format!("{version} ({git_sha})")
    };

    println!("cargo:rustc-env=BROUTER_BUILD_VERSION={version}");
    println!("cargo:rustc-env=BROUTER_BUILD_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=BROUTER_BUILD_RELEASE_TAG={release_tag}");
    println!("cargo:rustc-env=BROUTER_CLI_VERSION={cli_version}");
}

//! Subtle sidebar footer displaying the compiled UI release version, commit SHA,
//! optional backend API version mismatch indicator, and links to GitHub Releases / API docs.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{ServerVersionInfo, fetch_version};

/// Compiled UI version (from `BROUTER_VERSION` or `CARGO_PKG_VERSION`, without leading `v`).
pub const UI_VERSION: &str = env!("BROUTER_BUILD_VERSION");
/// Short 7-character git commit SHA injected at build time (empty if unavailable).
pub const UI_GIT_SHA: &str = env!("BROUTER_BUILD_GIT_SHA");
/// Exact release tag (e.g. `v0.4.0`) when built from a tagged release (empty otherwise).
pub const UI_RELEASE_TAG: &str = env!("BROUTER_BUILD_RELEASE_TAG");
/// Project repository URL from `Cargo.toml`.
pub const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");

fn trimmed_repo(repo_url: &str) -> &str {
    repo_url.trim_end_matches('/')
}

pub fn release_href(repo_url: &str, release_tag: &str) -> String {
    let base = trimmed_repo(repo_url);
    let tag = release_tag.trim();
    if tag.is_empty() {
        format!("{base}/releases")
    } else {
        format!("{base}/releases/tag/{tag}")
    }
}

pub fn commit_href(repo_url: &str, git_sha: &str) -> Option<String> {
    let sha = git_sha.trim();
    if sha.is_empty() {
        None
    } else {
        Some(format!("{}/commit/{sha}", trimmed_repo(repo_url)))
    }
}

pub fn format_build_tooltip(
    ui_version: &str,
    ui_sha: &str,
    server: Option<&ServerVersionInfo>,
) -> String {
    let mut tip = if ui_sha.is_empty() {
        format!("BRouter.courses UI v{ui_version}")
    } else {
        format!("BRouter.courses UI v{ui_version} ({ui_sha})")
    };
    if let Some(sv) = server {
        tip.push_str(" · API v");
        tip.push_str(&sv.version);
        if let Some(sha) = sv.git_sha.as_deref().filter(|s| !s.is_empty()) {
            tip.push_str(" (");
            tip.push_str(sha);
            tip.push(')');
        }
    }
    tip
}

#[component]
pub fn VersionFooter() -> impl IntoView {
    let server_version = RwSignal::new(None::<ServerVersionInfo>);

    Effect::new(move |_| {
        spawn_local(async move {
            if let Ok(info) = fetch_version().await {
                server_version.try_set(Some(info));
            }
        });
    });

    let release_url = release_href(REPO_URL, UI_RELEASE_TAG);
    let commit_url = commit_href(REPO_URL, UI_GIT_SHA);
    let version_label = format!("v{UI_VERSION}");

    view! {
        <footer
            class="sidebar-footer"
            data-version=UI_VERSION
            data-git-sha=UI_GIT_SHA
            aria-label="Application version"
        >
            <div class="sidebar-footer-meta">
                <a
                    class="version-link"
                    href=release_url
                    target="_blank"
                    rel="noopener noreferrer"
                    title=move || {
                        let sv = server_version.get();
                        format_build_tooltip(UI_VERSION, UI_GIT_SHA, sv.as_ref())
                    }
                >
                    {version_label}
                </a>
                {commit_url.map(|url| view! {
                    <span class="version-sep" aria-hidden="true">"·"</span>
                    <a
                        class="version-sha mono"
                        href=url
                        target="_blank"
                        rel="noopener noreferrer"
                        title="View build commit on GitHub"
                    >
                        {UI_GIT_SHA}
                    </a>
                })}
                {move || {
                    server_version
                        .get()
                        .filter(|sv| sv.version != UI_VERSION)
                        .map(|sv| {
                            let label = format!("API v{}", sv.version);
                            view! {
                                <span class="version-sep" aria-hidden="true">"·"</span>
                                <span
                                    class="version-api-mismatch"
                                    title="Backend API version differs from UI bundle version"
                                >
                                    {label}
                                </span>
                            }
                        })
                }}
            </div>
            <a
                class="version-doc-link"
                href="/api/docs"
                target="_blank"
                rel="noopener noreferrer"
                title="Open interactive OpenAPI & MCP documentation"
            >
                "API"
            </a>
        </footer>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_href_uses_tag_when_present_otherwise_releases_index() {
        assert_eq!(
            release_href("https://github.com/jb381/brouter-rust/", "v0.4.0"),
            "https://github.com/jb381/brouter-rust/releases/tag/v0.4.0"
        );
        assert_eq!(
            release_href("https://github.com/jb381/brouter-rust", ""),
            "https://github.com/jb381/brouter-rust/releases"
        );
    }

    #[test]
    fn commit_href_returns_none_when_sha_empty() {
        assert_eq!(commit_href("https://github.com/jb381/brouter-rust", ""), None);
        assert_eq!(
            commit_href("https://github.com/jb381/brouter-rust", "d6fc4f7"),
            Some("https://github.com/jb381/brouter-rust/commit/d6fc4f7".to_owned())
        );
    }

    #[test]
    fn build_tooltip_combines_ui_and_api_metadata() {
        assert_eq!(
            format_build_tooltip("0.4.0", "d6fc4f7", None),
            "BRouter.courses UI v0.4.0 (d6fc4f7)"
        );
        let sv = ServerVersionInfo {
            name: "brouter-server".to_owned(),
            version: "0.4.0".to_owned(),
            git_sha: Some("d6fc4f7".to_owned()),
            release_tag: Some("v0.4.0".to_owned()),
        };
        assert_eq!(
            format_build_tooltip("0.4.0", "d6fc4f7", Some(&sv)),
            "BRouter.courses UI v0.4.0 (d6fc4f7) · API v0.4.0 (d6fc4f7)"
        );
    }
}

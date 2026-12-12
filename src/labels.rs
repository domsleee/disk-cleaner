//! Fixed labels for terminal reports.
//! A directory name is a hint, never authorization to remove an item.
use std::path::Path;

pub(super) struct Hint {
    pub label: &'static str,
    pub review: bool,
}

// Skip the entire subtree, including when a query starts inside a bundle.
pub(super) fn installed_tree(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        || name.eq_ignore_ascii_case("Program Files")
        || name.eq_ignore_ascii_case("Program Files (x86)")
        || path.ends_with("AppData/Local/Programs")
        || path.ends_with("lib/node_modules")
        || path.ends_with("npm/node_modules")
        || matches!(
            path.to_str(),
            Some("/usr" | "/opt" | "/System" | "/Library" | "/snap")
        )
}

pub(super) fn folder(path: &Path) -> Option<Hint> {
    let name = path.file_name()?.to_str()?;
    let parent = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|p| p.to_str());
    let (label, review) = match (parent, name) {
        (_, ".git") => ("Git metadata", false),
        (_, "node_modules") => ("Node.js dependencies", true),
        (_, ".venv") => ("Python virtual environment", true),
        (Some(".gradle"), "caches") => ("Gradle caches", true),
        (Some("wrapper"), "dists") if path.ends_with(".gradle/wrapper/dists") => {
            ("Gradle distributions", true)
        }
        (_, ".next") => ("Next.js output", true),
        (_, ".turbo") => ("Turborepo cache", true),
        (_, ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | "__pycache__") => {
            ("Python cache", true)
        }
        (_, "target" | "build" | "dist") => ("Possible build output", true),
        (Some(".npm"), "_cacache") => ("npm cache", true),
        (Some(".npm"), "_npx") => ("npx cache", true),
        (Some(".cargo"), "registry") => ("Cargo registry", true),
        (Some("Xcode"), "DerivedData") => ("Xcode build data", true),
        (Some("avd"), name) if name.ends_with(".avd") => ("Android virtual device", true),
        (Some(".cache" | "Caches"), "pip") => ("pip cache", true),
        (Some(".cache" | "Caches"), "uv") => ("uv cache", true),
        (Some(".cache" | "Caches"), "huggingface") => ("Hugging Face models", false),
        (Some(".cache" | "Caches"), "whisper") => ("Whisper models", false),
        (Some("Caches"), "Homebrew") => ("Homebrew cache", true),
        (Some("Caches"), "ms-playwright") => ("Playwright browsers", true),
        _ => return None,
    };
    Some(Hint { label, review })
}

use std::fs;
use std::path::Path;

use ignore::gitignore::GitignoreBuilder;
use tempfile::TempDir;
use walkdir::WalkDir;

/// Shadow volumes paired with the `TempDir` that holds their shared empty
/// source file.  `None` means no shadow configuration was found.
type ShadowResult = (Vec<(String, String)>, Option<TempDir>);

/// Scan every directory-typed volume in `volumes` for shadow patterns.
///
/// Patterns are loaded from two sources, applied in this order:
/// 1. `global_shadow` — `~/.config/orka/orkashadow`, applies to every mount.
/// 2. `.orkashadow` at the root of each mounted directory, applies to that
///    mount only.
///
/// For each file matched by either source, a shadow volume pair
/// `(empty_source, container_path)` is returned.  Additionally, every file
/// named `.orkashadow` at any depth is always shadowed, independent of the
/// patterns, so the agent can neither read nor rewrite a shadow file to
/// weaken its own coverage on a subsequent run.
///
/// All shadow mounts share a single empty regular file as their host-side
/// source.  The caller must keep the returned `Option<TempDir>` alive until
/// the container exits; dropping it removes that source file.  `None` is
/// returned when no shadow configuration was found, and no temp dir is created.
///
/// Shadow volumes must be mounted `:ro` (read-only) so that writes from
/// inside the container are refused and never reach the host filesystem.
pub fn collect_shadow_volumes(
    volumes: &[crate::docker::Volume],
    global_shadow: &Path,
) -> Result<ShadowResult, String> {
    // Collect directory volumes — file mounts cannot have an .orkashadow.
    // Read-only volumes are scanned too: shadowing hides content, which a
    // read-only mount does not.
    let dir_volumes: Vec<(&str, &str)> = volumes
        .iter()
        .filter(|v| Path::new(v.host.as_str()).is_dir())
        .map(|v| (v.host.as_str(), v.container.as_str()))
        .collect();

    if dir_volumes.is_empty() {
        return Ok((vec![], None));
    }

    // Compute the container-side paths to shadow first; the empty source file
    // is only created if something actually needs shadowing.  Every mounted
    // directory is scanned regardless of whether a global or root-level
    // .orkashadow exists, because a nested .orkashadow must always be hidden
    // even when it is the only shadow configuration present.
    let mut container_paths: Vec<String> = Vec::new();
    for (host, container) in &dir_volumes {
        container_paths.extend(shadow_targets_for_dir(host, container, global_shadow)?);
    }

    if container_paths.is_empty() {
        return Ok((vec![], None));
    }

    // One empty regular file is the source for every shadow mount.
    // It is a plain file (not a device node) so tools inside the container
    // that stat the path see a regular zero-byte file rather than a chardev.
    let tmp = tempfile::tempdir().map_err(|e| format!("failed to create shadow temp dir: {e}"))?;
    let empty = tmp.path().join("empty");
    fs::write(&empty, b"").map_err(|e| format!("failed to create shadow source file: {e}"))?;
    let source = empty
        .to_str()
        .ok_or_else(|| "shadow temp path contains non-UTF-8 characters".to_string())?
        .to_string();

    let shadows = container_paths
        .into_iter()
        .map(|c| (source.clone(), c))
        .collect();

    Ok((shadows, Some(tmp)))
}

/// Return the container-side paths that must be shadowed for one mounted
/// directory.  A path is shadowed when it matches the combined global +
/// per-repo patterns, or when it is itself an `.orkashadow` file at any depth.
/// Shadowing every `.orkashadow` unconditionally keeps the agent from reading
/// which paths are hidden and — because shadow mounts are read-only — from
/// editing a shadow file to weaken coverage on a later run.
fn shadow_targets_for_dir(
    host_dir: &str,
    container_dir: &str,
    global_shadow: &Path,
) -> Result<Vec<String>, String> {
    let local_shadow = Path::new(host_dir).join(".orkashadow");
    let has_global = global_shadow.exists();
    let has_local = local_shadow.exists();

    // Build a matcher from whatever pattern sources exist.  With neither, the
    // matcher matches nothing and only literal `.orkashadow` files are
    // shadowed by the name check below.
    let mut builder = GitignoreBuilder::new(host_dir);
    // Global patterns are added first so per-repo patterns take precedence
    // (later entries win in gitignore semantics, including negation with !).
    if has_global {
        if let Some(err) = builder.add(global_shadow) {
            return Err(format!("{}: {err}", global_shadow.display()));
        }
    }
    if has_local {
        if let Some(err) = builder.add(&local_shadow) {
            return Err(format!("{host_dir}/.orkashadow: {err}"));
        }
    }
    let matcher = builder
        .build()
        .map_err(|e| format!("{host_dir}/.orkashadow: {e}"))?;

    let mut result = Vec::new();
    for entry in WalkDir::new(host_dir)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_shadow_file = path.file_name().is_some_and(|n| n == ".orkashadow");
        // matched_path_or_any_parents respects directory patterns (e.g. secrets/)
        // so files nested under a matched directory are caught too.
        if is_shadow_file || matcher.matched_path_or_any_parents(path, false).is_ignore() {
            let rel = path
                .strip_prefix(host_dir)
                .map_err(|e| format!("internal path strip error: {e}"))?;
            let container_path = Path::new(container_dir).join(rel);
            result.push(container_path.to_string_lossy().into_owned());
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Build a temp directory pre-populated with `(relative_path, content)` pairs.
    fn make_dir(files: &[(&str, &str)]) -> TempDir {
        let dir = tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        dir
    }

    fn run(dir: &TempDir) -> Vec<(String, String)> {
        let host = dir.path().to_str().unwrap().to_string();
        let no_global = Path::new("/tmp/orka-no-such-global-shadow-xyzzy");
        let (shadows, _tmp) =
            collect_shadow_volumes(&[crate::docker::Volume::rw(host.clone(), host)], no_global)
                .unwrap();
        shadows
    }

    #[test]
    fn no_orkashadow_returns_empty_and_no_tempdir() {
        let dir = make_dir(&[("main.rs", "fn main() {}")]);
        let host = dir.path().to_str().unwrap().to_string();
        let no_global = Path::new("/tmp/orka-no-such-global-shadow-xyzzy");
        let (shadows, tmp) =
            collect_shadow_volumes(&[crate::docker::Volume::rw(host.clone(), host)], no_global)
                .unwrap();
        assert!(shadows.is_empty());
        assert!(
            tmp.is_none(),
            "no TempDir should be created when no shadow files exist"
        );
    }

    #[test]
    fn simple_filename_pattern() {
        let dir = make_dir(&[
            (".orkashadow", ".env\n"),
            (".env", "SECRET=abc"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        // The matched file plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 2);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.env")));
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
    }

    #[test]
    fn wildcard_matches_multiple_files() {
        let dir = make_dir(&[
            (".orkashadow", "*.key\n"),
            ("private.key", "KEY"),
            ("server.key", "KEY"),
            ("readme.md", "docs"),
        ]);
        let shadows = run(&dir);
        // Two matched files plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 3);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
        assert_eq!(
            shadows.iter().filter(|(_, c)| c.ends_with(".key")).count(),
            2
        );
    }

    #[test]
    fn nested_directory_pattern() {
        let dir = make_dir(&[
            (".orkashadow", "secrets/\n"),
            ("secrets/api.key", "KEY"),
            ("secrets/token", "TOKEN"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        // Two matched files plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 3);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
    }

    #[test]
    fn globstar_pattern() {
        let dir = make_dir(&[
            (".orkashadow", "**/*.secret\n"),
            ("a/b/deep.secret", "x"),
            ("top.secret", "x"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        // Two matched files plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 3);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
    }

    #[test]
    fn shadow_source_is_empty_regular_file() {
        let dir = make_dir(&[(".orkashadow", ".env\n"), (".env", "SECRET=abc")]);
        let host = dir.path().to_str().unwrap().to_string();
        let no_global = Path::new("/tmp/orka-no-such-global-shadow-xyzzy");
        let (shadows, _tmp) =
            collect_shadow_volumes(&[crate::docker::Volume::rw(host.clone(), host)], no_global)
                .unwrap();
        let (source, _) = &shadows[0];
        let meta = fs::metadata(source).unwrap();
        assert!(meta.is_file(), "shadow source must be a regular file");
        assert_eq!(meta.len(), 0, "shadow source must be empty");
    }

    #[test]
    fn file_volume_is_skipped() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("somefile.txt");
        fs::write(&file, "content").unwrap();
        let path = file.to_str().unwrap().to_string();
        let no_global = Path::new("/tmp/orka-no-such-global-shadow-xyzzy");
        let (shadows, _tmp) =
            collect_shadow_volumes(&[crate::docker::Volume::rw(path.clone(), path)], no_global)
                .unwrap();
        assert!(shadows.is_empty());
    }

    #[test]
    fn global_shadow_applies_without_local() {
        let global_dir = tempdir().unwrap();
        let global_file = global_dir.path().join("orkashadow");
        fs::write(&global_file, ".env\n").unwrap();

        let dir = make_dir(&[(".env", "SECRET=abc"), ("main.rs", "fn main() {}")]);
        let host = dir.path().to_str().unwrap().to_string();
        let (shadows, _tmp) = collect_shadow_volumes(
            &[crate::docker::Volume::rw(host.clone(), host)],
            &global_file,
        )
        .unwrap();
        assert_eq!(shadows.len(), 1);
        assert!(shadows[0].1.ends_with("/.env"));
    }

    #[test]
    fn global_and_local_patterns_combine() {
        let global_dir = tempdir().unwrap();
        let global_file = global_dir.path().join("orkashadow");
        fs::write(&global_file, ".env\n").unwrap();

        let dir = make_dir(&[
            (".orkashadow", "*.key\n"),
            (".env", "SECRET=abc"),
            ("private.key", "KEY"),
            ("main.rs", "fn main() {}"),
        ]);
        let host = dir.path().to_str().unwrap().to_string();
        let (shadows, _tmp) = collect_shadow_volumes(
            &[crate::docker::Volume::rw(host.clone(), host)],
            &global_file,
        )
        .unwrap();
        // Global .env + local *.key match, plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 3);
        let container_paths: Vec<&str> = shadows.iter().map(|(_, c)| c.as_str()).collect();
        assert!(container_paths.iter().any(|p| p.ends_with("/.env")));
        assert!(container_paths.iter().any(|p| p.ends_with("/private.key")));
        assert!(container_paths.iter().any(|p| p.ends_with("/.orkashadow")));
    }

    #[test]
    fn orkashadow_file_is_always_shadowed() {
        let dir = make_dir(&[
            (".orkashadow", ".env\n"),
            (".env", "SECRET=abc"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
    }

    #[test]
    fn orkashadow_shadowed_even_when_empty() {
        // An .orkashadow with no patterns (or only comments) still hides itself.
        let dir = make_dir(&[(".orkashadow", "# nothing\n"), ("main.rs", "fn main() {}")]);
        let shadows = run(&dir);
        assert_eq!(shadows.len(), 1);
        assert!(shadows[0].1.ends_with("/.orkashadow"));
    }

    #[test]
    fn nested_orkashadow_is_always_shadowed() {
        // A shadow file in a subdirectory must be hidden even though only the
        // root .orkashadow is honored for pattern matching.
        let dir = make_dir(&[
            (".orkashadow", ".env\n"),
            ("sub/.orkashadow", "anything\n"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/sub/.orkashadow")));
    }

    #[test]
    fn nested_orkashadow_shadowed_without_root_or_global() {
        // Even when neither a global nor a root-level shadow file exists, a
        // lone nested .orkashadow is still hidden and made read-only.
        let dir = make_dir(&[("sub/.orkashadow", "secret\n"), ("main.rs", "fn main() {}")]);
        let shadows = run(&dir);
        assert_eq!(shadows.len(), 1);
        assert!(shadows[0].1.ends_with("/sub/.orkashadow"));
    }

    #[test]
    fn comment_lines_are_ignored() {
        let dir = make_dir(&[
            (".orkashadow", "# this is a comment\n.env\n"),
            (".env", "SECRET=abc"),
            ("main.rs", "fn main() {}"),
        ]);
        let shadows = run(&dir);
        // The matched file plus the always-shadowed .orkashadow stub.
        assert_eq!(shadows.len(), 2);
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.env")));
        assert!(shadows.iter().any(|(_, c)| c.ends_with("/.orkashadow")));
    }
}

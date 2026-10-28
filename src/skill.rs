//! The bundled `orka` skill, which tells the sandboxed agent how orka works.
//!
//! The skill's files are compiled into the binary.  Each run stages them in a
//! temp dir and mounts that read-only over `orka/` in the harness's skills
//! directory, hiding any host copy for the session.  The host is never
//! written, so sessions outside orka do not see the skill, and edits made
//! outside the sandbox do not change what the sandboxed agent reads.

use std::fs;
use std::path::Path;

use crate::cli::Harness;

/// Directory name of the skill inside every skills directory.
const SKILL_DIR: &str = "orka";

/// Every file of the skill, relative to its directory.  The docs keep their
/// relative links: `references/*.md` link to each other and to
/// `../config/*`.
const FILES: &[(&str, &str)] = &[
    ("SKILL.md", include_str!("../skill/SKILL.md")),
    ("config/config.yaml", include_str!("../config/config.yaml")),
    (
        "config/environments.yaml",
        include_str!("../config/environments.yaml"),
    ),
    ("config/orkashadow", include_str!("../config/orkashadow")),
    (
        "references/choosing-a-backend.md",
        include_str!("../docs/choosing-a-backend.md"),
    ),
    (
        "references/credential-proxy.md",
        include_str!("../docs/credential-proxy.md"),
    ),
    (
        "references/custom-base-image.md",
        include_str!("../docs/custom-base-image.md"),
    ),
    ("references/egress.md", include_str!("../docs/egress.md")),
    (
        "references/getting-started.md",
        include_str!("../docs/getting-started.md"),
    ),
    (
        "references/how-it-works.md",
        include_str!("../docs/how-it-works.md"),
    ),
    (
        "references/invocations.md",
        include_str!("../docs/invocations.md"),
    ),
    (
        "references/shadow-files.md",
        include_str!("../docs/shadow-files.md"),
    ),
    (
        "references/shell-completions.md",
        include_str!("../docs/shell-completions.md"),
    ),
    (
        "references/supported-platforms.md",
        include_str!("../docs/supported-platforms.md"),
    ),
    (
        "references/what-is-orka.md",
        include_str!("../docs/what-is-orka.md"),
    ),
    (
        "references/writing-a-preset.md",
        include_str!("../docs/writing-a-preset.md"),
    ),
];

/// Codex reads admin skills from this system location, which lives in the
/// image (or the bubblewrap root), so codex needs no mount point on the host.
const CODEX_ADMIN_SKILLS: &str = "/etc/codex/skills";

/// A staged copy of the skill and where to mount it.
pub struct Staged {
    /// Owns the staged files; keep alive until the sandbox exits.
    pub tmp: tempfile::TempDir,
    /// `(staged skill dir, sandbox path)` pairs, to be mounted read-only.
    pub mounts: Vec<(String, String)>,
}

/// Stage the skill and compute its mount points for `harness`.
///
/// `state` is the harness's `(host, sandbox)` state directory pair from
/// [`crate::docker::harness_state_dir`]; `home` is the invoking user's home,
/// which is also the sandbox home.
///
/// A mount point inside a bind-mounted host directory must exist before the
/// sandbox starts: an absent one is created by the OCI runtime as root inside
/// the user namespace, leaving a root- or subuid-owned directory on the host.
/// The empty `orka/` directory created here is that mount point.  An existing
/// host `orka/` is left as it is and hidden by the mount.
pub fn stage(harness: Harness, state: (&str, &str), home: &str) -> Result<Staged, String> {
    let (state_host, state_sandbox) = state;
    let tmp = tempfile::Builder::new()
        .prefix("orka-skill-")
        .tempdir()
        .map_err(|e| format!("failed to create temp dir for the orka skill: {e}"))?;
    let root = tmp.path().join(SKILL_DIR);
    for (rel, contents) in FILES {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        fs::write(&path, contents)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    let source = root
        .to_str()
        .ok_or("orka skill temp path is not UTF-8")?
        .to_string();

    let mut mounts = Vec::new();
    match harness {
        Harness::Pi => {
            let sub = format!("agent/skills/{SKILL_DIR}");
            create_mount_point(&format!("{state_host}/{sub}"))?;
            mounts.push((source.clone(), format!("{state_sandbox}/{sub}")));
        }
        Harness::Claude => {
            let sub = format!("skills/{SKILL_DIR}");
            create_mount_point(&format!("{state_host}/{sub}"))?;
            mounts.push((source.clone(), format!("{state_sandbox}/{sub}")));
        }
        Harness::Codex => {
            mounts.push((source.clone(), format!("{CODEX_ADMIN_SKILLS}/{SKILL_DIR}")));
        }
    }

    // Pi and codex also read ~/.agents/skills, which orka mounts from the
    // host.  A host copy there would collide with the bundled skill, and could
    // be stale or edited, so it is hidden too.  Only an existing one: creating
    // a mount point there would leave an empty skill directory on the host.
    let agents_copy = format!("{home}/.agents/skills/{SKILL_DIR}");
    if Path::new(&agents_copy).is_dir() {
        mounts.push((source, agents_copy));
    }

    Ok(Staged { tmp, mounts })
}

fn create_mount_point(path: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("failed to create {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged_file(staged: &Staged, rel: &str) -> String {
        let (source, _) = &staged.mounts[0];
        fs::read_to_string(Path::new(source).join(rel)).unwrap()
    }

    /// The frontmatter is what every harness indexes; a missing name or
    /// description keeps the skill from loading at all.
    #[test]
    fn skill_md_has_the_required_frontmatter() {
        let skill = FILES[0].1;
        let front = skill
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .map(|(f, _)| f)
            .expect("SKILL.md must start with YAML frontmatter");
        assert!(front.lines().any(|l| l == "name: orka"), "{front}");
        let description = front
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .expect("description is required");
        assert!(!description.is_empty() && description.len() <= 1024);
    }

    /// A doc page added under docs/ must be bundled, or the skill's reference
    /// set silently falls behind the published docs.
    #[test]
    fn every_doc_page_is_bundled() {
        let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
        for entry in fs::read_dir(docs).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name.ends_with(".md") {
                let rel = format!("references/{name}");
                assert!(
                    FILES.iter().any(|(p, _)| *p == rel),
                    "docs/{name} is not bundled into the orka skill"
                );
            }
        }
    }

    /// Relative links in the bundled markdown must resolve within the skill.
    #[test]
    fn relative_links_resolve_inside_the_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home").to_string_lossy().into_owned();
        let state = tmp.path().join("pi").to_string_lossy().into_owned();
        let staged = stage(Harness::Pi, (&state, "/home/u/.pi"), &home).unwrap();
        let root = Path::new(&staged.mounts[0].0);

        for (rel, contents) in FILES.iter().filter(|(p, _)| p.ends_with(".md")) {
            let dir = root.join(rel).parent().unwrap().to_path_buf();
            for target in contents
                .split("](")
                .skip(1)
                .filter_map(|s| s.split(')').next())
            {
                let target = target.split('#').next().unwrap();
                if target.is_empty() || target.contains("://") {
                    continue;
                }
                assert!(
                    dir.join(target).exists(),
                    "{rel} links to {target}, which is not in the skill"
                );
            }
        }
        // SKILL.md names its references in code spans rather than links.
        for (rel, _) in FILES {
            if rel.starts_with("references/") {
                assert!(root.join(rel).is_file());
            }
        }
        assert!(FILES[0].1.contains("references/egress.md"));
    }

    #[test]
    fn mount_points_per_harness() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home").to_string_lossy().into_owned();
        let host = tmp.path().join("state").to_string_lossy().into_owned();

        let pi = stage(Harness::Pi, (&host, "/home/u/.pi"), &home).unwrap();
        assert_eq!(pi.mounts.len(), 1);
        assert_eq!(pi.mounts[0].1, "/home/u/.pi/agent/skills/orka");
        assert!(Path::new(&format!("{host}/agent/skills/orka")).is_dir());

        let claude = stage(Harness::Claude, (&host, "/home/u/.claude"), &home).unwrap();
        assert_eq!(claude.mounts[0].1, "/home/u/.claude/skills/orka");
        assert!(Path::new(&format!("{host}/skills/orka")).is_dir());

        let codex_host = tmp.path().join("codex").to_string_lossy().into_owned();
        let codex = stage(Harness::Codex, (&codex_host, "/home/u/.codex"), &home).unwrap();
        assert_eq!(codex.mounts[0].1, "/etc/codex/skills/orka");
        assert!(
            !Path::new(&codex_host).exists(),
            "codex needs no host mount point"
        );

        assert!(staged_file(&pi, "SKILL.md").contains("name: orka"));
    }

    /// An existing host copy is hidden, never modified.
    #[test]
    fn existing_host_copies_are_shadowed_and_left_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let agents = home.join(".agents/skills/orka");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("SKILL.md"), "stale").unwrap();
        let host = tmp.path().join("state");
        let own = host.join("agent/skills/orka");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join("SKILL.md"), "edited").unwrap();

        let home = home.to_string_lossy().into_owned();
        let staged = stage(Harness::Pi, (&host.to_string_lossy(), "/home/u/.pi"), &home).unwrap();

        let targets: Vec<&str> = staged.mounts.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(
            targets,
            [
                "/home/u/.pi/agent/skills/orka".to_string(),
                format!("{home}/.agents/skills/orka")
            ]
        );
        assert_eq!(
            fs::read_to_string(agents.join("SKILL.md")).unwrap(),
            "stale"
        );
        assert_eq!(fs::read_to_string(own.join("SKILL.md")).unwrap(), "edited");
    }

    #[test]
    fn absent_agents_copy_is_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        let host = tmp.path().join("state").to_string_lossy().into_owned();
        let staged = stage(
            Harness::Codex,
            (&host, "/home/u/.codex"),
            &home.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(staged.mounts.len(), 1);
        assert!(!home.join(".agents/skills/orka").exists());
    }
}

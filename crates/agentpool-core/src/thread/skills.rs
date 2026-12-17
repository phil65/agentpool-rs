//! Headless local Agent Skills discovery (`.agents/skills`, `.claude/skills`) and
//! `SKILL.md` frontmatter metadata parser.
//!
//! Zero GPUI dependencies — designed to run on a background executor whenever the active
//! session's working directory changes.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::services::agent::SlashCommandUi;

const MAX_FRONTMATTER_BYTES: usize = 8 * 1024;

/// Where a locally discovered `SKILL.md` lives on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSkillScope {
    /// Inside the active workspace (`<cwd>/.agents/skills` or `<cwd>/.claude/skills`).
    Project,
    /// Inside the user's home directory (`~/.agents/skills` or `~/.claude/skills`).
    User,
}

/// A local skill discovered by scanning standard skill directories for `*/SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSkill {
    pub name: String,
    pub description: Option<String>,
    pub path: PathBuf,
    pub scope: LocalSkillScope,
}

/// Source classification for a skill shown in the Skills Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectableSkillSource {
    /// Advertised by the connected ACP agent (`AvailableCommand::Skill`), optionally also
    /// resolved to a local `SKILL.md`.
    Agent,
    /// Discovered locally in `<cwd>/.agents/skills` or `<cwd>/.claude/skills`.
    LocalProject,
    /// Discovered locally in `~/.agents/skills` or `~/.claude/skills`.
    LocalUser,
}

/// Unified skill entry presented in the Skills Inspector UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectableSkill {
    pub name: String,
    pub description: Option<String>,
    /// Path to `SKILL.md` when known (from ACP skill metadata or local discovery).
    pub path: Option<PathBuf>,
    pub source: InspectableSkillSource,
    /// Whether the connected ACP agent advertised this skill (so it can be attached as a chip).
    pub advertised_by_agent: bool,
}

/// Scan standard project (`.agents/skills`, `.claude/skills`) and user (`~/.agents/skills`,
/// `~/.claude/skills`) directories for `*/SKILL.md` skills.
pub fn scan_local_skills(cwd: &Path) -> Vec<LocalSkill> {
    let mut roots = vec![
        (cwd.join(".agents").join("skills"), LocalSkillScope::Project),
        (cwd.join(".claude").join("skills"), LocalSkillScope::Project),
    ];
    if let Some(home) = user_home_dir() {
        roots.push((home.join(".agents").join("skills"), LocalSkillScope::User));
        roots.push((home.join(".claude").join("skills"), LocalSkillScope::User));
    }
    scan_local_skills_in(&roots)
}

/// Deterministic variant of [`scan_local_skills`] taking explicit `(root_dir, scope)` pairs.
///
/// Roots are processed in priority order; duplicate skill names (case-insensitive) keep
/// the first occurrence.
pub fn scan_local_skills_in(roots: &[(PathBuf, LocalSkillScope)]) -> Vec<LocalSkill> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<LocalSkill> = Vec::new();

    for (root, scope) in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut child_dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        child_dirs.sort();

        for dir in child_dirs {
            let Some(skill_file) = find_skill_markdown(&dir) else {
                continue;
            };
            let fallback_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("skill")
                .to_string();
            let (parsed_name, description) = read_skill_frontmatter(&skill_file);
            let name = parsed_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(fallback_name);
            let key = name.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            out.push(LocalSkill {
                name,
                description,
                path: skill_file,
                scope: *scope,
            });
        }
    }

    out.sort_by_key(|a| a.name.to_ascii_lowercase());
    out
}

/// Resolve a skill name to a readable `SKILL.md` file path using ACP-advertised skill
/// metadata first and locally discovered skills as a fallback.
pub fn resolve_skill_path(
    skill_name: &str,
    agent_commands: &[SlashCommandUi],
    local_skills: &[LocalSkill],
) -> Option<PathBuf> {
    if let Some(cmd) = agent_commands
        .iter()
        .find(|c| c.is_skill && c.name.eq_ignore_ascii_case(skill_name))
        && let Some(path) = &cmd.path
    {
        return Some(normalize_skill_file_path(path));
    }

    local_skills
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(skill_name))
        .map(|s| s.path.clone())
}

/// Merge ACP-advertised skills with locally discovered skills into a deduplicated list for
/// the Skills Inspector.
pub fn merge_skills_for_inspector(
    agent_commands: &[SlashCommandUi],
    local_skills: &[LocalSkill],
) -> Vec<InspectableSkill> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut items: Vec<InspectableSkill> = Vec::new();

    for cmd in agent_commands.iter().filter(|c| c.is_skill) {
        let key = cmd.name.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let local_match = local_skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(&cmd.name));
        let path = cmd
            .path
            .as_deref()
            .map(normalize_skill_file_path)
            .or_else(|| local_match.map(|s| s.path.clone()));
        let description = if !cmd.description.trim().is_empty() {
            Some(cmd.description.clone())
        } else {
            local_match.and_then(|s| s.description.clone())
        };
        items.push(InspectableSkill {
            name: cmd.name.clone(),
            description,
            path,
            source: InspectableSkillSource::Agent,
            advertised_by_agent: true,
        });
    }

    for local in local_skills {
        let key = local.name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let source = match local.scope {
            LocalSkillScope::Project => InspectableSkillSource::LocalProject,
            LocalSkillScope::User => InspectableSkillSource::LocalUser,
        };
        items.push(InspectableSkill {
            name: local.name.clone(),
            description: local.description.clone(),
            path: Some(local.path.clone()),
            source,
            advertised_by_agent: false,
        });
    }

    items
}

/// If an ACP agent reports a skill's containing directory instead of its `SKILL.md` file,
/// resolve to `<dir>/SKILL.md` (or `<dir>/skill.md`).
fn normalize_skill_file_path(path: &Path) -> PathBuf {
    if path.is_dir()
        && let Some(md) = find_skill_markdown(path)
    {
        return md;
    }
    path.to_path_buf()
}

fn find_skill_markdown(dir: &Path) -> Option<PathBuf> {
    let upper = dir.join("SKILL.md");
    if upper.is_file() {
        return Some(upper);
    }
    let lower = dir.join("skill.md");
    if lower.is_file() {
        return Some(lower);
    }
    None
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn read_skill_frontmatter(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(file) = std::fs::File::open(path) else {
        return (None, None);
    };
    let mut bytes = Vec::with_capacity(1024);
    if file
        .take(MAX_FRONTMATTER_BYTES as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return (None, None);
    }
    let content = String::from_utf8_lossy(&bytes);
    parse_skill_frontmatter(&content)
}

/// Extract `(name, description)` from optional YAML frontmatter delimited by `---` lines.
pub fn parse_skill_frontmatter(content: &str) -> (Option<String>, Option<String>) {
    let trimmed = content.trim_start_matches('\u{feff}');
    let mut lines = trimmed.lines();
    let Some(first) = lines.next() else {
        return (None, None);
    };
    if first.trim() != "---" {
        return (None, None);
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut pending_folded_desc = false;

    for raw in lines {
        let trimmed_line = raw.trim();
        if trimmed_line == "---" || trimmed_line == "..." {
            break;
        }
        if pending_folded_desc {
            if raw.starts_with(' ') || raw.starts_with('\t') {
                if !trimmed_line.is_empty() {
                    match &mut description {
                        Some(existing) => {
                            existing.push(' ');
                            existing.push_str(trimmed_line);
                        }
                        None => description = Some(trimmed_line.to_string()),
                    }
                }
                continue;
            }
            pending_folded_desc = false;
        }

        if let Some((key, val)) = raw.split_once(':') {
            let key = key.trim();
            let val = val.trim();
            match key {
                "name" if name.is_none() => {
                    let cleaned = unquote_yaml_scalar(val);
                    if !cleaned.is_empty() {
                        name = Some(cleaned);
                    }
                }
                "description" if description.is_none() => {
                    if matches!(val, "|" | ">" | "|-" | ">-") {
                        pending_folded_desc = true;
                    } else {
                        let cleaned = unquote_yaml_scalar(val);
                        if !cleaned.is_empty() {
                            description = Some(cleaned);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    (name, description)
}

fn unquote_yaml_scalar(val: &str) -> String {
    let v = val.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        v[1..v.len() - 1].trim().to_string()
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_multiline_yaml_frontmatter() {
        let inline = "---\nname: \"rust-review\"\ndescription: 'Deep Rust code review checklist'\n---\n# Body\n";
        assert_eq!(
            parse_skill_frontmatter(inline),
            (
                Some("rust-review".to_string()),
                Some("Deep Rust code review checklist".to_string()),
            )
        );

        let folded = "---\nname: deploy-guide\ndescription: >-\n  Step-by-step release\n  automation guide.\n---\nBody\n";
        assert_eq!(
            parse_skill_frontmatter(folded),
            (
                Some("deploy-guide".to_string()),
                Some("Step-by-step release automation guide.".to_string()),
            )
        );

        assert_eq!(
            parse_skill_frontmatter("# No frontmatter\nHello"),
            (None, None)
        );
    }

    #[test]
    fn scans_local_skills_deduplicates_by_priority_and_resolves_paths() {
        let dir =
            std::env::temp_dir().join(format!("agentpool-skills-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let proj_agents = dir.join("proj/.agents/skills");
        let proj_claude = dir.join("proj/.claude/skills");
        let user_agents = dir.join("home/.agents/skills");

        std::fs::create_dir_all(proj_agents.join("shared-skill")).unwrap();
        std::fs::write(
            proj_agents.join("shared-skill/SKILL.md"),
            "---\nname: shared-skill\ndescription: Project priority copy\n---\n# Project\n",
        )
        .unwrap();

        std::fs::create_dir_all(proj_claude.join("no-frontmatter")).unwrap();
        std::fs::write(
            proj_claude.join("no-frontmatter/SKILL.md"),
            "# Plain markdown skill\n",
        )
        .unwrap();

        std::fs::create_dir_all(user_agents.join("shared-skill")).unwrap();
        std::fs::write(
            user_agents.join("shared-skill/SKILL.md"),
            "---\nname: shared-skill\ndescription: User fallback copy\n---\n# User\n",
        )
        .unwrap();

        std::fs::create_dir_all(user_agents.join("global-helper")).unwrap();
        std::fs::write(
            user_agents.join("global-helper/skill.md"),
            "---\nname: global-helper\ndescription: Global helper\n---\n",
        )
        .unwrap();

        let discovered = scan_local_skills_in(&[
            (proj_agents.clone(), LocalSkillScope::Project),
            (proj_claude.clone(), LocalSkillScope::Project),
            (user_agents.clone(), LocalSkillScope::User),
            (dir.join("does-not-exist"), LocalSkillScope::User),
        ]);

        assert_eq!(discovered.len(), 3);
        assert_eq!(discovered[0].name, "global-helper");
        assert_eq!(discovered[0].scope, LocalSkillScope::User);

        assert_eq!(discovered[1].name, "no-frontmatter");
        assert_eq!(discovered[1].description, None);
        assert_eq!(discovered[1].scope, LocalSkillScope::Project);

        assert_eq!(discovered[2].name, "shared-skill");
        assert_eq!(
            discovered[2].description.as_deref(),
            Some("Project priority copy")
        );
        assert_eq!(discovered[2].scope, LocalSkillScope::Project);

        let agent_cmds = vec![SlashCommandUi {
            name: "shared-skill".to_string(),
            description: "From agent".to_string(),
            input_hint: None,
            is_skill: true,
            path: None,
        }];
        let resolved = resolve_skill_path("shared-skill", &agent_cmds, &discovered);
        assert_eq!(resolved, Some(proj_agents.join("shared-skill/SKILL.md")));

        let merged = merge_skills_for_inspector(&agent_cmds, &discovered);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].name, "shared-skill");
        assert_eq!(merged[0].source, InspectableSkillSource::Agent);
        assert!(merged[0].advertised_by_agent);
        assert_eq!(
            merged[0].path,
            Some(proj_agents.join("shared-skill/SKILL.md"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

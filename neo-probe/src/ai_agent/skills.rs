//! `agentskills.io`-compliant Hermes `SKILL.md` and `MEMORY.md` distiller with path jailing.

use crate::ai_agent::constitution::CONSTITUTION_VERSION;
use crate::ai_agent::learning::PlaybookArmStats;
use crate::ai_agent::operations::OperationalAction;
use crate::ai_agent::perception::AnomalyKind;
use crate::ai_agent::taint::redact_secrets_in_text;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

/// Minimum number of successful trials before distilling a playbook into a Hermes skill.
pub const MIN_TRIALS_FOR_SKILL: u64 = 2;

/// Summary metadata for a distilled procedural skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    /// Validated lowercase slug (`^[a-z0-9-]{3,64}$`).
    pub slug: String,
    /// Human-readable title.
    pub title: String,
    /// Anomaly class this skill handles.
    pub anomaly: AnomalyKind,
    /// Proven defensive action.
    pub action: OperationalAction,
    /// Empirical trial count supporting this skill.
    pub trials: u64,
    /// Exponentially weighted mean SLI reward in basis points.
    pub ewma_reward_bps: i32,
    /// Last update timestamp in Unix milliseconds.
    pub updated_at_unix_ms: u64,
}

#[derive(Debug, Clone)]
struct DistilledSkill {
    summary: SkillSummary,
    markdown: String,
}

/// Distills constitutionally safe, empirically proven playbooks into Hermes `SKILL.md` artifacts.
#[derive(Debug, Default)]
pub struct HermesSkillDistiller {
    root_dir: Option<PathBuf>,
    skills: BTreeMap<String, DistilledSkill>,
}

/// An owned read lets the runtime release the distiller lock before disk I/O.
pub(crate) enum SkillRead {
    Cached(String),
    File {
        root: PathBuf,
        path: PathBuf,
        max_bytes: usize,
    },
}

impl SkillRead {
    pub(crate) fn read(self) -> io::Result<String> {
        let (root, path, max_bytes) = match self {
            Self::Cached(text) => return Ok(text),
            Self::File {
                root,
                path,
                max_bytes,
            } => (root, path, max_bytes),
        };
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(ErrorKind::NotFound.into());
        }
        let canonical = fs::canonicalize(&path)?;
        if !canonical.starts_with(root) {
            return Err(ErrorKind::NotFound.into());
        }
        let file = fs::File::open(canonical)?;
        if file.metadata()?.len() > max_bytes as u64 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        // Recheck the bound while reading in case a writer grew the file.
        let mut bytes = Vec::new();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(ErrorKind::FileTooLarge.into());
        }
        String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData.into())
    }
}

impl HermesSkillDistiller {
    /// Creates an in-memory distiller with no filesystem output.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Creates a distiller jailed to `skills_dir` (canonicalized; rejects symlinked root).
    pub fn with_directory(skills_dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = skills_dir.as_ref();
        if let Ok(meta) = fs::symlink_metadata(dir)
            && meta.file_type().is_symlink()
        {
            return Err("skills_dir must not be a symlink".to_owned());
        }
        fs::create_dir_all(dir).map_err(|e| format!("failed to create skills_dir: {e}"))?;
        let canonical =
            fs::canonicalize(dir).map_err(|e| format!("failed to canonicalize skills_dir: {e}"))?;
        Ok(Self {
            root_dir: Some(canonical),
            skills: BTreeMap::new(),
        })
    }

    /// Evaluates whether a playbook arm qualifies for distillation and persists its `SKILL.md`
    /// (plus refreshed `MEMORY.md`) when configured with a jailed directory.
    #[allow(clippy::too_many_arguments)]
    pub fn maybe_distill(
        &mut self,
        anomaly: AnomalyKind,
        action: OperationalAction,
        stats: PlaybookArmStats,
        observed_height: u32,
        now_unix_ms: u64,
        latest_summary: &str,
    ) -> Result<Option<SkillSummary>, String> {
        if stats.trials < MIN_TRIALS_FOR_SKILL
            || stats.ewma_reward_bps <= 0
            || stats.auto_rollbacks > 0
        {
            return Ok(None);
        }

        let slug = skill_slug(anomaly, action);
        validate_slug(&slug)?;
        let title = format!("Guard {anomaly:?} via {action:?}");
        let scrubbed_note = redact_secrets_in_text(latest_summary);
        let markdown = format!(
            "---\n\
             name: {slug}\n\
             description: Proven Neo-RS autonomous defense playbook for {anomaly:?} using {action:?}.\n\
             constitution: {CONSTITUTION_VERSION}\n\
             ---\n\n\
             # {title}\n\n\
             ## Trigger Signature\n\
             - Anomaly: `{anomaly:?}`\n\
             - Recommended Action: `{action:?}`\n\
             - Latest Verified Height: `{observed_height}`\n\n\
             ## Empirical Evidence\n\
             - Trials: `{}`\n\
             - EWMA SLI Delta: `+{} bps`\n\
             - Auto-Rollbacks: `{}`\n\
             - Notes: {scrubbed_note}\n\n\
             ## Constitutional Guardrails\n\
             - Submit via MCP 2.0 `neo_ai_propose_defense` with a valid `X-Neo-Agent-Capability` token.\n\
             - Bind to an authentic deterministic evidence ID and SHA-256 hash.\n\
             - Never touch private keys, wallets, consensus watermarks, or seed/trusted peers.\n",
            stats.trials, stats.ewma_reward_bps, stats.auto_rollbacks
        );

        let summary = SkillSummary {
            slug: slug.clone(),
            title,
            anomaly,
            action,
            trials: stats.trials,
            ewma_reward_bps: stats.ewma_reward_bps,
            updated_at_unix_ms: now_unix_ms,
        };

        if let Some(root) = &self.root_dir {
            write_jailed_skill(root, &slug, &markdown)?;
        }

        self.skills.insert(
            slug,
            DistilledSkill {
                summary: summary.clone(),
                markdown,
            },
        );

        if let Some(root) = &self.root_dir {
            let memory_md = self.render_memory_index();
            write_jailed_file(root, Path::new("MEMORY.md"), &memory_md)?;
        }

        Ok(Some(summary))
    }

    /// Lists all distilled skill summaries sorted by slug.
    #[must_use]
    pub fn list_skills(&self) -> Vec<SkillSummary> {
        self.skills.values().map(|s| s.summary.clone()).collect()
    }

    /// Reads the `SKILL.md` contents for `slug` after validating the slug.
    #[must_use]
    pub fn read_skill(&self, slug: &str) -> Option<String> {
        self.read_skill_bounded(slug, usize::MAX).ok()
    }

    /// Reads a jailed skill or returns `FileTooLarge` without returning a prefix.
    pub fn read_skill_bounded(&self, slug: &str, max_bytes: usize) -> io::Result<String> {
        self.prepare_skill_read(slug, max_bytes)?.read()
    }

    pub(crate) fn prepare_skill_read(&self, slug: &str, max_bytes: usize) -> io::Result<SkillRead> {
        validate_slug(slug).map_err(|_| ErrorKind::NotFound)?;
        if let Some(skill) = self.skills.get(slug) {
            if skill.markdown.len() > max_bytes {
                return Err(ErrorKind::FileTooLarge.into());
            }
            return Ok(SkillRead::Cached(skill.markdown.clone()));
        }
        let root = self.root_dir.as_ref().ok_or(ErrorKind::NotFound)?;
        let path = root.join(slug).join("SKILL.md");
        Ok(SkillRead::File {
            root: root.clone(),
            path,
            max_bytes,
        })
    }

    fn render_memory_index(&self) -> String {
        let mut out = format!(
            "# Neo-RS Autonomous Guardian Memory\n\n\
             Constitution: `{CONSTITUTION_VERSION}`\n\n\
             ## Distilled Playbooks\n"
        );
        for skill in self.skills.values() {
            out.push_str(&format!(
                "- `{}` ({:?} -> {:?}, trials={}, ewma=+{} bps)\n",
                skill.summary.slug,
                skill.summary.anomaly,
                skill.summary.action,
                skill.summary.trials,
                skill.summary.ewma_reward_bps
            ));
        }
        out
    }
}

/// Validates a skill slug against `^[a-z0-9-]{3,64}$`.
pub fn validate_slug(slug: &str) -> Result<(), String> {
    let bytes = slug.as_bytes();
    if bytes.len() < 3 || bytes.len() > 64 {
        return Err("skill slug length must be between 3 and 64".to_owned());
    }
    if bytes.starts_with(b"-") || bytes.ends_with(b"-") {
        return Err("skill slug must not start or end with '-'".to_owned());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(
            "skill slug must contain only lowercase ASCII letters, digits, or '-'".to_owned(),
        );
    }
    Ok(())
}

fn skill_slug(anomaly: AnomalyKind, action: OperationalAction) -> String {
    let sanitize = |raw: String| -> String {
        let mut out = String::new();
        for ch in raw.chars() {
            if ch.is_ascii_uppercase() && !out.is_empty() {
                out.push('-');
            }
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
            }
        }
        out
    };
    let mut slug = format!(
        "{}-{}",
        sanitize(format!("{anomaly:?}")),
        sanitize(format!("{action:?}"))
    );
    if slug.len() > 64 {
        slug.truncate(64);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    slug
}

fn write_jailed_skill(root: &Path, slug: &str, markdown: &str) -> Result<(), String> {
    let skill_dir = root.join(slug);
    if let Ok(meta) = fs::symlink_metadata(&skill_dir)
        && meta.file_type().is_symlink()
    {
        return Err("skill directory must not be a symlink".to_owned());
    }
    fs::create_dir_all(&skill_dir).map_err(|e| format!("failed to create skill dir: {e}"))?;
    let canonical_dir = fs::canonicalize(&skill_dir)
        .map_err(|e| format!("failed to canonicalize skill dir: {e}"))?;
    if !canonical_dir.starts_with(root) {
        return Err("skill directory escapes configured root".to_owned());
    }
    write_jailed_file(root, Path::new(&format!("{slug}/SKILL.md")), markdown)
}

fn write_jailed_file(root: &Path, rel: &Path, content: &str) -> Result<(), String> {
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err("relative path escapes skills root".to_owned());
    }
    let target = root.join(rel);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err("skill target file must not be a symlink".to_owned());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "skill target missing parent".to_owned())?;
    let canonical_parent =
        fs::canonicalize(parent).map_err(|e| format!("failed to canonicalize parent: {e}"))?;
    if !canonical_parent.starts_with(root) {
        return Err("skill target escapes configured root".to_owned());
    }
    fs::write(&target, content).map_err(|e| format!("failed to write skill artifact: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_skill_reads_check_complete_utf8_and_recover_after_oversize() {
        let root = tempfile::tempdir().unwrap();
        let distiller = HermesSkillDistiller::with_directory(root.path()).unwrap();
        let slug = "local-only";
        let dir = root.path().join(slug);
        fs::create_dir(&dir).unwrap();
        let file = dir.join("SKILL.md");
        let cap = 1024 * 1024;
        for size in [cap - 1, cap, cap + 1, cap * 2, 64] {
            let data = format!("雨{}", "a".repeat(size - 3));
            fs::write(&file, &data).unwrap();
            let got = distiller.read_skill_bounded(slug, cap);
            if size > cap {
                assert_eq!(got.unwrap_err().kind(), ErrorKind::FileTooLarge);
            } else {
                assert_eq!(got.unwrap(), data);
            }
        }
        fs::write(&file, [0xff]).unwrap();
        assert_eq!(
            distiller.read_skill_bounded(slug, cap).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(distiller.read_skill_bounded("../outside", cap).is_err());
        assert!(distiller.read_skill_bounded("missing", cap).is_err());
    }

    #[test]
    fn distiller_writes_jailed_secret_free_skill_and_rejects_traversal() {
        assert!(validate_slug("../escape").is_err());
        assert!(validate_slug("a").is_err());
        assert!(validate_slug("Bad_Slug").is_err());
        assert!(validate_slug("p2p-peer-misbehavior-quarantine-peer-ip").is_ok());

        let dir = tempfile::tempdir().expect("tempdir");
        let mut distiller = HermesSkillDistiller::with_directory(dir.path()).expect("distiller");

        // Insufficient trials -> no skill emitted.
        let none = distiller
            .maybe_distill(
                AnomalyKind::P2pPeerMisbehavior,
                OperationalAction::QuarantinePeerIp,
                PlaybookArmStats {
                    trials: 1,
                    ewma_reward_bps: 800,
                    auto_rollbacks: 0,
                },
                50,
                1_000,
                "single trial",
            )
            .expect("maybe_distill");
        assert!(none.is_none());

        // Rollback history blocks distillation.
        let blocked = distiller
            .maybe_distill(
                AnomalyKind::P2pPeerMisbehavior,
                OperationalAction::QuarantinePeerIp,
                PlaybookArmStats {
                    trials: 3,
                    ewma_reward_bps: 500,
                    auto_rollbacks: 1,
                },
                51,
                2_000,
                "regressed once",
            )
            .expect("maybe_distill");
        assert!(blocked.is_none());

        // Proven playbook emits SKILL.md and MEMORY.md with secrets scrubbed.
        let summary = distiller
            .maybe_distill(
                AnomalyKind::P2pPeerMisbehavior,
                OperationalAction::QuarantinePeerIp,
                PlaybookArmStats {
                    trials: 3,
                    ewma_reward_bps: 900,
                    auto_rollbacks: 0,
                },
                52,
                3_000,
                "verified recovery bearer=secret-token-never-write",
            )
            .expect("maybe_distill")
            .expect("skill emitted");
        assert_eq!(distiller.list_skills().len(), 1);
        let md = distiller.read_skill(&summary.slug).expect("read skill");
        assert_eq!(
            distiller
                .read_skill_bounded(&summary.slug, md.len())
                .unwrap(),
            md
        );
        assert_eq!(
            distiller
                .read_skill_bounded(&summary.slug, md.len() - 1)
                .unwrap_err()
                .kind(),
            ErrorKind::FileTooLarge
        );
        assert!(md.starts_with("---\nname: "));
        assert!(!md.contains("secret-token-never-write"));
        assert!(md.contains("[REDACTED]"));
        assert!(dir.path().join("MEMORY.md").exists());
        assert!(distiller.read_skill("../MEMORY.md").is_none());
    }
}

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::language_config::{DetectedDependency, Language};
use crate::sisu_specs::workspace_state::{SHARDS_DIR_NAME, SISU_DIR_NAME};

const TAR_BLOCK_SIZE: usize = 512;
#[allow(dead_code)]
const ZSTD_COMPRESSION_LEVEL: i32 = 3;
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Normalize any pack or shard identifier representation (such as
/// `"python:pydantic:2.14"`, `"python/pydantic/2.14"`, `"Python-Pydantic-2.14"`,
/// or `"python_pydantic_2_14"`) into the canonical lowercase underscore form
/// (`"python_pydantic_2_14"`).
pub fn normalize_shard_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Framework + normalized version selection used to resolve and unpack a single
/// language/framework knowledge shard into `<project_root>/.sisu/shards/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameworkSpec {
    /// Normalized lowercase framework name (e.g. `"pydantic"`, `"threejs"`, `"axum"`).
    pub name: String,
    /// Normalized `major.minor` version (e.g. `"2.14"`) so patch bumps match cleanly.
    pub version: String,
    /// Original user-provided version if normalization shortened it (e.g. `"2.14.4"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_version: Option<String>,
}

impl FrameworkSpec {
    /// Create and validate a `FrameworkSpec`, normalizing the framework name to
    /// lowercase and normalizing `major.minor[.patch...]` versions to `major.minor`.
    pub fn new(name: impl AsRef<str>, version: impl AsRef<str>) -> Result<Self> {
        let name = validate_framework_name(name.as_ref())?;
        let (version, raw_version) = normalize_framework_version(version.as_ref())?;
        Ok(Self {
            name,
            version,
            raw_version,
        })
    }

    /// Parse shorthand framework specs such as `"pydantic@2.14"`, `"pydantic:2.14.4"`,
    /// or `"pydantic==2.14.4"`.
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        let split = trimmed
            .split_once("==")
            .or_else(|| trimmed.split_once('@'))
            .or_else(|| trimmed.split_once(':'));

        match split {
            Some((name, version)) => Self::new(name, version),
            None => bail!(
                "invalid framework spec '{trimmed}': expected '<name>@<version>' (e.g. pydantic@2.14)"
            ),
        }
    }

    /// Canonical shard identifier matching `.sisu/shards/<shard_id>/`, e.g.
    /// `"python_pydantic_2_14"` or `"typescript_threejs_0_168"`.
    pub fn shard_id(&self, language: Language) -> String {
        let lang = language.slug();
        let fw = normalize_shard_id(&self.name);
        let ver = normalize_shard_id(&self.version);
        format!("{lang}_{fw}_{ver}")
    }

    /// Relative `.tar.zst` candidate paths checked inside each shard store directory
    /// in priority order:
    /// 1. `<shard_id>.tar.zst` (e.g. `python_pydantic_2_14.tar.zst`)
    /// 2. `<lang>/<framework>/<version>.tar.zst` (e.g. `python/pydantic/2.14.tar.zst`)
    /// 3. `<lang>/<framework>/<framework>_<ver_underscored>.tar.zst`
    /// 4. `<lang>/<shard_id>.tar.zst`
    /// 5. `<lang>/<framework>_<ver_underscored>.tar.zst` (e.g. `python/pydantic_2_14.tar.zst`)
    pub fn archive_candidates(&self, language: Language) -> Vec<PathBuf> {
        let shard_id = self.shard_id(language);
        let lang = language.slug();
        let fw_under = normalize_shard_id(&self.name);
        let ver_under = normalize_shard_id(&self.version);

        vec![
            PathBuf::from(format!("{shard_id}.tar.zst")),
            PathBuf::from(lang)
                .join(&self.name)
                .join(format!("{}.tar.zst", self.version)),
            PathBuf::from(lang)
                .join(&self.name)
                .join(format!("{fw_under}_{ver_under}.tar.zst")),
            PathBuf::from(lang).join(format!("{shard_id}.tar.zst")),
            PathBuf::from(lang).join(format!("{fw_under}_{ver_under}.tar.zst")),
        ]
    }
}

impl fmt::Display for FrameworkSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.raw_version {
            Some(raw) => write!(f, "{} {} (normalized from {raw})", self.name, self.version),
            None => write!(f, "{} {}", self.name, self.version),
        }
    }
}

/// Outcome of ensuring the project's required framework shard under
/// `<project_root>/.sisu/shards/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardUnpackStatus {
    /// No framework/version was selected for this project.
    NotRequested,
    /// The needed shard was already unpacked in `<project_root>/.sisu/shards/<shard_id>/`.
    AlreadyUnpacked {
        shard_id: String,
        target_dir: PathBuf,
    },
    /// Unpacked only the needed `.tar.zst` archive into `<project_root>/.sisu/shards/<shard_id>/`.
    Unpacked {
        shard_id: String,
        archive_path: PathBuf,
        target_dir: PathBuf,
        files_extracted: usize,
    },
    /// Framework was recorded in `.sisu/spec.toml`, but its `.tar.zst` archive was not found locally.
    MissingArchive {
        shard_id: String,
        expected_archive_path: PathBuf,
        searched_dirs: Vec<PathBuf>,
    },
}

#[allow(dead_code)]
impl ShardUnpackStatus {
    pub fn shard_id(&self) -> Option<&str> {
        match self {
            Self::NotRequested => None,
            Self::AlreadyUnpacked { shard_id, .. }
            | Self::Unpacked { shard_id, .. }
            | Self::MissingArchive { shard_id, .. } => Some(shard_id.as_str()),
        }
    }

    pub fn unpacked_dir(&self) -> Option<&Path> {
        match self {
            Self::AlreadyUnpacked { target_dir, .. } | Self::Unpacked { target_dir, .. } => {
                Some(target_dir.as_path())
            }
            Self::NotRequested | Self::MissingArchive { .. } => None,
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(
            self,
            Self::NotRequested | Self::AlreadyUnpacked { .. } | Self::Unpacked { .. }
        )
    }
}

impl fmt::Display for ShardUnpackStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRequested => write!(f, "none (no framework selected)"),
            Self::AlreadyUnpacked {
                shard_id,
                target_dir,
            } => write!(f, "reused {shard_id} -> {}", target_dir.display()),
            Self::Unpacked {
                shard_id,
                archive_path,
                target_dir,
                files_extracted,
            } => write!(
                f,
                "unpacked {shard_id} ({files_extracted} files) from {} -> {}",
                archive_path.display(),
                target_dir.display()
            ),
            Self::MissingArchive {
                shard_id,
                expected_archive_path,
                ..
            } => write!(
                f,
                "missing local archive for {shard_id} (place .tar.zst at {})",
                expected_archive_path.display()
            ),
        }
    }
}

/// Path to `<project_dir>/.sisu/shards`.
pub fn project_shards_dir(project_dir: &Path) -> PathBuf {
    project_dir.join(SISU_DIR_NAME).join(SHARDS_DIR_NAME)
}

/// Locate the `.tar.zst` archive for `(language, framework)` across `search_dirs`.
pub fn find_shard_archive(
    language: Language,
    framework: &FrameworkSpec,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let candidates = framework.archive_candidates(language);
    for base in search_dirs {
        for rel in &candidates {
            let full = base.join(rel);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

/// List shard directory names currently unpacked under `<project_dir>/.sisu/shards/`.
#[allow(dead_code)]
pub fn list_unpacked_shards(project_dir: &Path) -> Result<Vec<String>> {
    let dir = project_shards_dir(project_dir);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read shards directory {}", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && entry.path().is_dir() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Ensure `<project_dir>/.sisu/shards/` exists and unpack ONLY the single needed
/// framework shard (if a framework was selected and its archive is found locally).
///
/// - Never unpacks unrelated shards from `search_dirs`.
/// - Reuses an already-unpacked non-empty shard directory without re-extracting.
/// - Returns `Ok(ShardUnpackStatus::MissingArchive { .. })` when the archive has
///   not been downloaded/placed yet, while always returning `Err` on corrupted or
///   unsafe archives.
pub fn ensure_project_shard(
    project_dir: &Path,
    language: Language,
    framework: Option<&FrameworkSpec>,
    search_dirs: &[PathBuf],
) -> Result<ShardUnpackStatus> {
    let shards_root = project_shards_dir(project_dir);
    fs::create_dir_all(&shards_root)
        .with_context(|| format!("failed to create {}", shards_root.display()))?;

    let Some(framework) = framework else {
        return Ok(ShardUnpackStatus::NotRequested);
    };

    let shard_id = framework.shard_id(language);
    let target_dir = shards_root.join(&shard_id);

    if is_non_empty_dir(&target_dir)? {
        return Ok(ShardUnpackStatus::AlreadyUnpacked {
            shard_id,
            target_dir,
        });
    }

    if let Some(archive_path) = find_shard_archive(language, framework, search_dirs) {
        let files_extracted = unpack_shard_archive(&archive_path, &target_dir, &shard_id)?;
        return Ok(ShardUnpackStatus::Unpacked {
            shard_id,
            archive_path,
            target_dir,
            files_extracted,
        });
    }

    let expected_archive_path = search_dirs
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("~/.sisu/shards"))
        .join(format!("{shard_id}.tar.zst"));

    Ok(ShardUnpackStatus::MissingArchive {
        shard_id,
        expected_archive_path,
        searched_dirs: search_dirs.to_vec(),
    })
}

/// Strict variant of [`ensure_project_shard`] that errors if a requested shard
/// archive cannot be found locally.
#[allow(dead_code)]
pub fn ensure_project_shard_strict(
    project_dir: &Path,
    language: Language,
    framework: &FrameworkSpec,
    search_dirs: &[PathBuf],
) -> Result<PathBuf> {
    match ensure_project_shard(project_dir, language, Some(framework), search_dirs)? {
        ShardUnpackStatus::AlreadyUnpacked { target_dir, .. }
        | ShardUnpackStatus::Unpacked { target_dir, .. } => Ok(target_dir),
        ShardUnpackStatus::MissingArchive {
            shard_id,
            expected_archive_path,
            searched_dirs,
        } => bail!(
            "framework shard '{shard_id}' not found (expected {} ; searched: {})",
            expected_archive_path.display(),
            searched_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ShardUnpackStatus::NotRequested => unreachable!(),
    }
}

/// Per-dependency outcome when dynamically matching manifest dependencies against
/// locally available framework shards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardMatchOutcome {
    /// Matched an available shard (`shard_id`, e.g. `"python_pydantic_2_14"`).
    Matched(String),
    /// No matching shard found locally; carries a non-fatal warning message.
    Unmatched(String),
}

impl ShardMatchOutcome {
    pub fn matched_shard_id(&self) -> Option<&str> {
        match self {
            Self::Matched(id) => Some(id.as_str()),
            Self::Unmatched(_) => None,
        }
    }

    pub fn is_matched(&self) -> bool {
        matches!(self, Self::Matched(_))
    }
}

impl fmt::Display for ShardMatchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Matched(shard_id) => write!(f, "Matched({shard_id})"),
            Self::Unmatched(warning) => write!(f, "Unmatched: {warning}"),
        }
    }
}

/// Dynamic match result for a single dependency declared in a project manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyShardStatus {
    pub dependency: DetectedDependency,
    pub framework: Option<FrameworkSpec>,
    pub outcome: ShardMatchOutcome,
    pub archive_path: Option<PathBuf>,
}

/// Metadata for a framework shard dynamically discovered in a shard search dir or
/// already unpacked inside `<project_dir>/.sisu/shards/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableShard {
    pub language: Language,
    pub framework: FrameworkSpec,
    pub shard_id: String,
    pub archive_path: Option<PathBuf>,
}

/// Dynamically scan `search_dirs` (and `<project_dir>/.sisu/shards/` if given) to
/// discover all available framework shards for `language` without hardcoding any
/// framework names.
pub fn discover_available_shards(
    language: Language,
    search_dirs: &[PathBuf],
    project_dir: Option<&Path>,
) -> Vec<AvailableShard> {
    let mut found: Vec<AvailableShard> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    let mut push_shard = |framework: FrameworkSpec, archive_path: Option<PathBuf>| {
        let shard_id = framework.shard_id(language);
        if seen_ids.insert(shard_id.clone()) {
            found.push(AvailableShard {
                language,
                framework,
                shard_id,
                archive_path,
            });
        }
    };

    // 1. Check already-unpacked shard directories inside the project first.
    if let Some(pdir) = project_dir {
        if let Ok(unpacked_names) = list_unpacked_shards(pdir) {
            for name in unpacked_names {
                if let Some(fw) = parse_shard_id_for_language(&name, language) {
                    push_shard(fw, None);
                }
            }
        }
    }

    let lang_slug = language.slug();
    for base in search_dirs {
        if !base.is_dir() {
            continue;
        }
        // Layout A: `<base>/<lang>_<fw>_<ver>.tar.zst`
        if let Ok(entries) = fs::read_dir(base) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(stem) = strip_tar_zst(&entry.file_name().to_string_lossy()) {
                        if let Some(fw) = parse_shard_id_for_language(stem, language) {
                            push_shard(fw, Some(path));
                        }
                    }
                }
            }
        }

        // Layout B/C/D: `<base>/<lang>/...`
        let lang_dir = base.join(lang_slug);
        if let Ok(entries) = fs::read_dir(&lang_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    // `<base>/<lang>/<lang>_<fw>_<ver>.tar.zst` OR `<base>/<lang>/<fw>_<ver>.tar.zst`
                    if let Some(stem) = strip_tar_zst(&entry.file_name().to_string_lossy()) {
                        if let Some(fw) = parse_shard_id_for_language(stem, language)
                            .or_else(|| parse_framework_version_stem(stem))
                        {
                            push_shard(fw, Some(path));
                        }
                    }
                } else if path.is_dir() {
                    // `<base>/<lang>/<framework>/<version>.tar.zst`
                    // or `<base>/<lang>/<framework>/<framework>_<ver_under>.tar.zst`
                    let fw_dir_name = entry.file_name().to_string_lossy().into_owned();
                    let fw_slug = fw_dir_name.to_ascii_lowercase().replace('-', "_");
                    if let Ok(sub_entries) = fs::read_dir(&path) {
                        for sub in sub_entries.flatten() {
                            let sub_path = sub.path();
                            if !sub_path.is_file() {
                                continue;
                            }
                            let sub_name = sub.file_name().to_string_lossy().into_owned();
                            let Some(stem) = strip_tar_zst(&sub_name) else {
                                continue;
                            };
                            let version_candidate = if let Some(rest) =
                                stem.strip_prefix(&format!("{fw_slug}_"))
                            {
                                rest.replace('_', ".")
                            } else {
                                stem.to_owned()
                            };
                            if let Ok(fw) = FrameworkSpec::new(&fw_dir_name, &version_candidate) {
                                push_shard(fw, Some(sub_path));
                            }
                        }
                    }
                }
            }
        }
    }

    found
}

/// Match detected manifest dependencies dynamically against available shards
/// without hardcoding any framework. Returns a per-dependency status
/// (`Matched(shard_id)` vs `Unmatched(warning)`). Missing shards never error.
pub fn match_dependencies_to_shards(
    project_dir: &Path,
    language: Language,
    dependencies: &[DetectedDependency],
    search_dirs: &[PathBuf],
) -> Vec<DependencyShardStatus> {
    let available = discover_available_shards(language, search_dirs, Some(project_dir));
    let mut results = Vec::with_capacity(dependencies.len());

    for dep in dependencies {
        let dep_slug = dep.name.replace('-', "_");

        if let Some(ver_raw) = dep.version.as_deref() {
            match FrameworkSpec::new(&dep.name, ver_raw) {
                Ok(fw) => {
                    let shard_id = fw.shard_id(language);
                    let unpacked_target = project_shards_dir(project_dir).join(&shard_id);
                    let already_unpacked = is_non_empty_dir(&unpacked_target).unwrap_or(false);
                    let archive_path = find_shard_archive(language, &fw, search_dirs);

                    if already_unpacked || archive_path.is_some() {
                        results.push(DependencyShardStatus {
                            dependency: dep.clone(),
                            framework: Some(fw),
                            outcome: ShardMatchOutcome::Matched(shard_id),
                            archive_path,
                        });
                    } else {
                        let other_versions: Vec<String> = available
                            .iter()
                            .filter(|s| s.framework.name.replace('-', "_") == dep_slug)
                            .map(|s| s.framework.version.clone())
                            .collect();
                        let warning = if other_versions.is_empty() {
                            format!(
                                "no local shard found for {} dependency '{}' {} (expected {}.tar.zst)",
                                language.slug(),
                                dep.name,
                                fw.version,
                                shard_id
                            )
                        } else {
                            format!(
                                "no local shard matching {} dependency '{}' {} (available versions: {})",
                                language.slug(),
                                dep.name,
                                fw.version,
                                other_versions.join(", ")
                            )
                        };
                        results.push(DependencyShardStatus {
                            dependency: dep.clone(),
                            framework: Some(fw),
                            outcome: ShardMatchOutcome::Unmatched(warning),
                            archive_path: None,
                        });
                    }
                }
                Err(err) => {
                    results.push(DependencyShardStatus {
                        dependency: dep.clone(),
                        framework: None,
                        outcome: ShardMatchOutcome::Unmatched(format!(
                            "skipped dependency '{}' ({}): {err}",
                            dep.name, dep.source_file
                        )),
                        archive_path: None,
                    });
                }
            }
        } else {
            // Unpinned dependency: match against highest available version shard for this framework.
            let mut matching: Vec<&AvailableShard> = available
                .iter()
                .filter(|s| s.framework.name.replace('-', "_") == dep_slug)
                .collect();
            matching.sort_by(|a, b| compare_version_desc(&a.framework.version, &b.framework.version));

            if let Some(best) = matching.first() {
                results.push(DependencyShardStatus {
                    dependency: dep.clone(),
                    framework: Some(best.framework.clone()),
                    outcome: ShardMatchOutcome::Matched(best.shard_id.clone()),
                    archive_path: best.archive_path.clone(),
                });
            } else {
                results.push(DependencyShardStatus {
                    dependency: dep.clone(),
                    framework: None,
                    outcome: ShardMatchOutcome::Unmatched(format!(
                        "no local shard found for unpinned {} dependency '{}' (from {})",
                        language.slug(),
                        dep.name,
                        dep.source_file
                    )),
                    archive_path: None,
                });
            }
        }
    }

    results
}

/// Auto-detect and unpack ONLY the manifest dependencies that match available
/// local shards. Unmatched dependencies produce non-fatal warnings and never
/// fail workspace setup; corrupted/unsafe archives still return `Err`.
pub fn ensure_detected_project_shards(
    project_dir: &Path,
    language: Language,
    dependencies: &[DetectedDependency],
    search_dirs: &[PathBuf],
) -> Result<(Vec<DependencyShardStatus>, Vec<ShardUnpackStatus>)> {
    let shards_root = project_shards_dir(project_dir);
    fs::create_dir_all(&shards_root)
        .with_context(|| format!("failed to create {}", shards_root.display()))?;

    let matches = match_dependencies_to_shards(project_dir, language, dependencies, search_dirs);
    let mut unpack_statuses = Vec::new();

    for status in &matches {
        if let (ShardMatchOutcome::Matched(_), Some(fw)) = (&status.outcome, &status.framework) {
            let unpacked =
                ensure_project_shard(project_dir, language, Some(fw), search_dirs)?;
            unpack_statuses.push(unpacked);
        }
    }

    Ok((matches, unpack_statuses))
}

fn strip_tar_zst(filename: &str) -> Option<&str> {
    filename.strip_suffix(".tar.zst")
}

/// Parse a canonical shard ID like `"python_pydantic_2_14"` or `"rust_axum_0_8"`
/// for the given `language` into a [`FrameworkSpec`].
fn parse_shard_id_for_language(shard_id: &str, language: Language) -> Option<FrameworkSpec> {
    let normalized = normalize_shard_id(shard_id);
    let prefix = format!("{}_", language.slug());
    let rest = normalized.strip_prefix(&prefix)?;
    parse_framework_version_stem(rest)
}

/// Parse `<framework>_<major>[_<minor>...]` (e.g. `"pydantic_2_14"`) into a [`FrameworkSpec`].
fn parse_framework_version_stem(stem: &str) -> Option<FrameworkSpec> {
    let normalized = normalize_shard_id(stem);
    let segments: Vec<&str> = normalized.split('_').collect();
    if segments.len() < 2 {
        return None;
    }

    // Collect trailing numeric version segments (e.g. `["2", "14"]` -> `"2.14"`).
    let mut ver_start = segments.len();
    while ver_start > 1 && segments[ver_start - 1].bytes().all(|b| b.is_ascii_digit()) {
        ver_start -= 1;
    }
    if ver_start == segments.len() {
        return None;
    }

    let fw_name = segments[..ver_start].join("_");
    let version = segments[ver_start..].join(".");
    FrameworkSpec::new(&fw_name, &version).ok()
}

fn compare_version_desc(a: &str, b: &str) -> std::cmp::Ordering {
    let parse_nums = |s: &str| -> Vec<u64> {
        s.split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    parse_nums(b).cmp(&parse_nums(a)).then_with(|| b.cmp(a))
}

/// Pack `source_dir` into a standard `.tar.zst` compressed framework shard archive.
/// Returns the number of regular files written into the archive.
#[allow(dead_code)]
pub fn pack_shard_archive(source_dir: &Path, output_archive: &Path) -> Result<usize> {
    if !source_dir.is_dir() {
        bail!(
            "shard source path is not a directory: {}",
            source_dir.display()
        );
    }
    if let Some(parent) = output_archive.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
    }

    let mut entries = Vec::new();
    collect_sorted_entries(source_dir, Path::new(""), &mut entries)?;
    if !entries.iter().any(|(_, is_dir)| !is_dir) {
        bail!(
            "shard source directory {} contains no files to pack",
            source_dir.display()
        );
    }

    let file = File::create(output_archive)
        .with_context(|| format!("failed to create shard archive {}", output_archive.display()))?;
    let mut encoder = zstd::stream::Encoder::new(BufWriter::new(file), ZSTD_COMPRESSION_LEVEL)
        .with_context(|| {
            format!(
                "failed to initialize zstd encoder for {}",
                output_archive.display()
            )
        })?;

    let mut files_written = 0usize;
    for (rel_path, is_dir) in entries {
        let rel_str = path_to_posix(&rel_path)?;
        if is_dir {
            let dir_name = format!("{rel_str}/");
            write_tar_header(&mut encoder, &dir_name, 0, b'5', 0o755)?;
        } else {
            let full_path = source_dir.join(&rel_path);
            let meta = fs::metadata(&full_path)
                .with_context(|| format!("failed to stat {}", full_path.display()))?;
            let size = meta.len();
            write_tar_header(&mut encoder, &rel_str, size, b'0', 0o644)?;

            let mut src = File::open(&full_path)
                .with_context(|| format!("failed to open {}", full_path.display()))?;
            let copied = io::copy(&mut src, &mut encoder)
                .with_context(|| format!("failed to archive {}", full_path.display()))?;
            if copied != size {
                bail!(
                    "short read while archiving {} (expected {size} bytes, copied {copied})",
                    full_path.display()
                );
            }
            let pad = padding_for(size);
            if pad > 0 {
                encoder.write_all(&[0u8; TAR_BLOCK_SIZE][..pad])?;
            }
            files_written += 1;
        }
    }

    // Standard POSIX tar EOF marker: two 512-byte zero blocks.
    encoder.write_all(&[0u8; TAR_BLOCK_SIZE * 2])?;
    let mut writer = encoder.finish().with_context(|| {
        format!(
            "failed to finalize zstd archive {}",
            output_archive.display()
        )
    })?;
    writer.flush()?;

    Ok(files_written)
}

/// Safely decompress and unpack a `.tar.zst` framework shard archive into
/// `target_dir` using an atomic staging directory.
///
/// Rejects path traversal (`..`), absolute paths, backslashes, symlinks/hardlinks,
/// device nodes, corrupt tar checksums, and empty archives. If the archive wraps
/// all contents inside a single `<shard_id>/` directory, that wrapper is unwrapped
/// automatically so `target_dir` holds the shard files directly.
pub fn unpack_shard_archive(
    archive_path: &Path,
    target_dir: &Path,
    shard_id: &str,
) -> Result<usize> {
    let parent = target_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid shard target path {}", target_dir.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;

    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_dir = parent.join(format!(".{shard_id}.tmp-{}-{seq}", std::process::id()));
    let _cleanup = TempDirGuard::new(&staging_dir);
    fs::create_dir_all(&staging_dir)
        .with_context(|| format!("failed to create staging dir {}", staging_dir.display()))?;

    let file = File::open(archive_path)
        .with_context(|| format!("failed to open shard archive {}", archive_path.display()))?;
    let mut decoder = zstd::stream::Decoder::new(BufReader::new(file)).with_context(|| {
        format!(
            "failed to initialize zstd decoder for {}",
            archive_path.display()
        )
    })?;

    let files_extracted = extract_tar_stream(&mut decoder, &staging_dir).with_context(|| {
        format!(
            "failed to extract shard archive {}",
            archive_path.display()
        )
    })?;

    if files_extracted == 0 {
        bail!(
            "shard archive {} contained no files",
            archive_path.display()
        );
    }

    // If the archive wrapped everything inside `<shard_id>/`, promote that inner directory.
    let source_to_promote = single_matching_wrapper_dir(&staging_dir, shard_id)?
        .unwrap_or_else(|| staging_dir.clone());

    if target_dir.exists() {
        fs::remove_dir_all(target_dir).with_context(|| {
            format!(
                "failed to replace existing empty shard dir {}",
                target_dir.display()
            )
        })?;
    }

    fs::rename(&source_to_promote, target_dir).with_context(|| {
        format!(
            "failed to move unpacked shard into {}",
            target_dir.display()
        )
    })?;

    Ok(files_extracted)
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn extract_tar_stream<R: Read>(reader: &mut R, dest_dir: &Path) -> Result<usize> {
    let mut header = [0u8; TAR_BLOCK_SIZE];
    let mut pending_gnu_longname: Option<String> = None;
    let mut pending_pax_path: Option<String> = None;
    let mut pending_pax_size: Option<u64> = None;
    let mut files_extracted = 0usize;

    loop {
        if !read_tar_header_block(reader, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }

        verify_tar_checksum(&header)?;
        let header_size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];

        match typeflag {
            b'L' => {
                // GNU LongName extension applies to the immediately following entry.
                let data = read_entry_bytes(reader, header_size)?;
                let name = String::from_utf8(trim_trailing_nul(&data).to_vec())
                    .context("invalid UTF-8 in GNU long filename tar entry")?;
                pending_gnu_longname = Some(name);
            }
            b'x' => {
                // PAX extended header applies to the immediately following entry.
                let data = read_entry_bytes(reader, header_size)?;
                let (pax_path, pax_size) = parse_pax_records(&data)?;
                if pax_path.is_some() {
                    pending_pax_path = pax_path;
                }
                if pax_size.is_some() {
                    pending_pax_size = pax_size;
                }
            }
            b'g' => {
                // PAX global extended header: consume and skip safely.
                skip_entry_bytes(reader, header_size)?;
            }
            b'0' | 0 | b'5' => {
                let size = pending_pax_size.take().unwrap_or(header_size);
                let raw_name = pending_pax_path
                    .take()
                    .or_else(|| pending_gnu_longname.take())
                    .unwrap_or_else(|| parse_ustar_path(&header));

                let rel_path = sanitize_tar_rel_path(&raw_name)?;
                if typeflag == b'5' {
                    if !rel_path.as_os_str().is_empty() {
                        fs::create_dir_all(dest_dir.join(&rel_path))?;
                    }
                    if size > 0 {
                        skip_entry_bytes(reader, size)?;
                    }
                } else {
                    if rel_path.as_os_str().is_empty() {
                        bail!("shard archive contains regular file with empty path");
                    }
                    let out_path = dest_dir.join(&rel_path);
                    if let Some(parent) = out_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut out_file = File::create(&out_path)
                        .with_context(|| format!("failed to create {}", out_path.display()))?;
                    copy_exact_bytes(reader, &mut out_file, size)?;
                    let pad = padding_for(size);
                    if pad > 0 {
                        let mut discard = [0u8; TAR_BLOCK_SIZE];
                        reader
                            .read_exact(&mut discard[..pad])
                            .context("unexpected EOF while skipping tar block padding")?;
                    }
                    files_extracted += 1;
                }
            }
            other => {
                bail!(
                    "unsupported or unsafe tar entry type '{}' (0x{:02x}) in shard archive",
                    if other.is_ascii_graphic() {
                        other as char
                    } else {
                        '?'
                    },
                    other
                );
            }
        }
    }

    Ok(files_extracted)
}

fn read_tar_header_block<R: Read>(reader: &mut R, buf: &mut [u8; TAR_BLOCK_SIZE]) -> Result<bool> {
    let mut read_total = 0;
    while read_total < TAR_BLOCK_SIZE {
        let n = reader.read(&mut buf[read_total..])?;
        if n == 0 {
            if read_total == 0 {
                return Ok(false);
            }
            bail!("truncated tar header ({read_total} of {TAR_BLOCK_SIZE} bytes)");
        }
        read_total += n;
    }
    Ok(true)
}

fn verify_tar_checksum(header: &[u8; TAR_BLOCK_SIZE]) -> Result<()> {
    let expected = parse_octal(&header[148..156]).context("invalid tar header checksum field")?;
    let mut unsigned_sum: u64 = 0;
    for (idx, &byte) in header.iter().enumerate() {
        let val = if (148..156).contains(&idx) {
            b' '
        } else {
            byte
        };
        unsigned_sum += u64::from(val);
    }
    if unsigned_sum != expected {
        bail!("corrupt tar header checksum (expected {expected}, computed {unsigned_sum})");
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field)
        .context("non-UTF-8 octal field in tar header")?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).with_context(|| format!("invalid octal value '{text}'"))
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU/POSIX base-256 big-endian size encoding for very large files.
        let mut val: u64 = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_shl(8)
                .ok_or_else(|| anyhow::anyhow!("tar entry size overflow"))?
                | u64::from(b);
        }
        return Ok(val);
    }
    parse_octal(field).context("invalid tar entry size")
}

fn parse_ustar_path(header: &[u8; TAR_BLOCK_SIZE]) -> String {
    let name = cstr_from_field(&header[0..100]);
    let is_ustar = &header[257..262] == b"ustar";
    if is_ustar {
        let prefix = cstr_from_field(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn cstr_from_field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Parse POSIX PAX extended header records (`<decimal_byte_len> <key>=<raw_value>\n`)
/// directly on raw bytes without upfront UTF-8 decoding of the entire header.
///
/// Validates record byte lengths, delimiters, newline terminators, and UTF-8 for
/// supported fields (`path`, `size`), while safely ignoring binary/non-UTF-8
/// extended attributes such as macOS `bsdtar`'s `SCHILY.xattr.com.apple.provenance`.
fn parse_pax_records(data: &[u8]) -> Result<(Option<String>, Option<u64>)> {
    let mut path = None;
    let mut size = None;
    let mut offset = 0usize;

    while offset < data.len() {
        let remaining = &data[offset..];
        let Some(space_rel) = remaining.iter().position(|&b| b == b' ') else {
            bail!(
                "malformed PAX extended header at byte {offset}: missing length delimiter"
            );
        };
        if space_rel == 0 || space_rel > 20 {
            bail!(
                "malformed PAX extended header at byte {offset}: invalid length field"
            );
        }

        let len_bytes = &remaining[..space_rel];
        if !len_bytes.iter().all(|b| b.is_ascii_digit()) {
            bail!(
                "malformed PAX extended header at byte {offset}: non-numeric record length"
            );
        }
        let len_str = std::str::from_utf8(len_bytes)
            .context("invalid PAX record length field")?;
        let record_len: usize = len_str
            .parse()
            .with_context(|| format!("invalid PAX record length '{len_str}'"))?;

        // Minimum valid record covers `<len> <k>=\n`, so strictly greater than digits + space + newline.
        let min_len = space_rel + 3;
        if record_len < min_len {
            bail!(
                "malformed PAX extended header at byte {offset}: record length {record_len} too small"
            );
        }
        let end = offset
            .checked_add(record_len)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "malformed PAX extended header at byte {offset}: record length {record_len} exceeds payload size {}",
                    data.len()
                )
            })?;

        let record = &data[offset..end];
        if record.last() != Some(&b'\n') {
            bail!(
                "malformed PAX extended header at byte {offset}: record missing trailing newline"
            );
        }

        let kv = &record[space_rel + 1..record_len - 1];
        let Some(eq_rel) = kv.iter().position(|&b| b == b'=') else {
            bail!(
                "malformed PAX extended header at byte {offset}: missing '=' separator"
            );
        };

        let key_bytes = &kv[..eq_rel];
        let val_bytes = &kv[eq_rel + 1..];
        let key = std::str::from_utf8(key_bytes)
            .with_context(|| format!("non-UTF-8 PAX key at byte {offset}"))?;
        if key.is_empty() {
            bail!("malformed PAX extended header at byte {offset}: empty key");
        }

        match key {
            "path" => {
                let val = std::str::from_utf8(val_bytes)
                    .context("non-UTF-8 PAX 'path' value in shard archive")?;
                path = Some(val.to_owned());
            }
            "size" => {
                let val = std::str::from_utf8(val_bytes)
                    .context("non-UTF-8 PAX 'size' value in shard archive")?;
                size = Some(
                    val.parse::<u64>()
                        .with_context(|| format!("invalid PAX size '{val}'"))?,
                );
            }
            // Ignore unknown/platform extended attributes (e.g. `SCHILY.xattr.*`,
            // `LIBARCHIVE.xattr.*`, `mtime`) even when their payload is raw binary.
            _ => {}
        }

        offset = end;
    }

    Ok((path, size))
}

fn read_entry_bytes<R: Read>(reader: &mut R, size: u64) -> Result<Vec<u8>> {
    let len = usize::try_from(size).context("tar metadata entry too large")?;
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .context("unexpected EOF reading tar metadata entry")?;
    let pad = padding_for(size);
    if pad > 0 {
        let mut discard = [0u8; TAR_BLOCK_SIZE];
        reader
            .read_exact(&mut discard[..pad])
            .context("unexpected EOF reading tar metadata padding")?;
    }
    Ok(buf)
}

fn skip_entry_bytes<R: Read>(reader: &mut R, size: u64) -> Result<()> {
    let total = size + padding_for(size) as u64;
    let mut limited = reader.take(total);
    let copied = io::copy(&mut limited, &mut io::sink())?;
    if copied != total {
        bail!("unexpected EOF skipping tar entry payload");
    }
    Ok(())
}

fn copy_exact_bytes<R: Read, W: Write>(reader: &mut R, writer: &mut W, size: u64) -> Result<()> {
    let mut limited = reader.take(size);
    let copied = io::copy(&mut limited, writer)?;
    if copied != size {
        bail!("unexpected EOF extracting tar file (expected {size} bytes, got {copied})");
    }
    Ok(())
}

fn trim_trailing_nul(data: &[u8]) -> &[u8] {
    let mut end = data.len();
    while end > 0 && data[end - 1] == 0 {
        end -= 1;
    }
    &data[..end]
}

fn sanitize_tar_rel_path(raw: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        bail!("tar entry path contains NUL byte");
    }
    if raw.starts_with('/') || raw.contains('\\') {
        bail!("unsafe path in shard archive: '{raw}'");
    }

    let mut clean = PathBuf::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            bail!("path traversal detected in shard archive: '{raw}'");
        }
        if segment.contains(':') {
            bail!("unsafe path component '{segment}' in shard archive: '{raw}'");
        }
        clean.push(segment);
    }

    // Secondary verification via std::path::Component.
    for comp in clean.components() {
        if !matches!(comp, Component::Normal(_)) {
            bail!("unsafe path component in shard archive: '{raw}'");
        }
    }

    Ok(clean)
}

#[allow(dead_code)]
fn write_tar_header<W: Write>(
    writer: &mut W,
    path: &str,
    size: u64,
    typeflag: u8,
    mode: u32,
) -> Result<()> {
    let bytes = path.as_bytes();
    let (prefix_bytes, name_bytes) = if bytes.len() <= 100 {
        (&[][..], bytes)
    } else if let Some((prefix, name)) = split_ustar_prefix_name(bytes) {
        (prefix, name)
    } else {
        // Emit GNU LongName header before the actual entry header.
        let mut long_payload = bytes.to_vec();
        long_payload.push(0);
        write_raw_ustar_header(
            writer,
            b"",
            b"././@LongLink",
            long_payload.len() as u64,
            b'L',
            0o644,
        )?;
        writer.write_all(&long_payload)?;
        let pad = padding_for(long_payload.len() as u64);
        if pad > 0 {
            writer.write_all(&[0u8; TAR_BLOCK_SIZE][..pad])?;
        }
        (&[][..], &bytes[..100])
    };

    write_raw_ustar_header(writer, prefix_bytes, name_bytes, size, typeflag, mode)
}

#[allow(dead_code)]
fn split_ustar_prefix_name(path_bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    for (idx, &b) in path_bytes.iter().enumerate() {
        if b == b'/' {
            let prefix = &path_bytes[..idx];
            let name = &path_bytes[idx + 1..];
            if !prefix.is_empty() && !name.is_empty() && prefix.len() <= 155 && name.len() <= 100 {
                return Some((prefix, name));
            }
        }
    }
    None
}

#[allow(dead_code)]
fn write_raw_ustar_header<W: Write>(
    writer: &mut W,
    prefix: &[u8],
    name: &[u8],
    size: u64,
    typeflag: u8,
    mode: u32,
) -> Result<()> {
    let mut header = [0u8; TAR_BLOCK_SIZE];
    header[..name.len()].copy_from_slice(name);
    write_octal_field(&mut header[100..108], u64::from(mode))?;
    write_octal_field(&mut header[108..116], 0)?;
    write_octal_field(&mut header[116..124], 0)?;
    write_octal_field(&mut header[124..136], size)?;
    write_octal_field(&mut header[136..148], 0)?;

    // Fill checksum field with ASCII spaces while computing checksum.
    header[148..156].fill(b' ');
    header[156] = typeflag;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        header[345..345 + prefix.len()].copy_from_slice(prefix);
    }

    let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    let chk_str = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk_str.as_bytes());

    writer.write_all(&header)?;
    Ok(())
}

#[allow(dead_code)]
fn write_octal_field(dst: &mut [u8], val: u64) -> Result<()> {
    let digits = dst.len() - 1;
    let formatted = format!("{val:0width$o}", width = digits);
    if formatted.len() > digits {
        bail!("value {val} does not fit in {digits}-digit tar octal field");
    }
    dst[..digits].copy_from_slice(formatted.as_bytes());
    dst[digits] = 0;
    Ok(())
}

fn padding_for(size: u64) -> usize {
    let rem = (size % TAR_BLOCK_SIZE as u64) as usize;
    if rem == 0 {
        0
    } else {
        TAR_BLOCK_SIZE - rem
    }
}

#[allow(dead_code)]
fn collect_sorted_entries(
    base_dir: &Path,
    rel_prefix: &Path,
    out: &mut Vec<(PathBuf, bool)>,
) -> Result<()> {
    let current = if rel_prefix.as_os_str().is_empty() {
        base_dir.to_path_buf()
    } else {
        base_dir.join(rel_prefix)
    };

    let mut children: Vec<_> = fs::read_dir(&current)
        .with_context(|| format!("failed to read directory {}", current.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    children.sort_by_key(|e| e.file_name());

    for entry in children {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            bail!(
                "refusing to pack symlink into shard archive: {}",
                entry.path().display()
            );
        }
        let rel = rel_prefix.join(entry.file_name());
        if file_type.is_dir() {
            out.push((rel.clone(), true));
            collect_sorted_entries(base_dir, &rel, out)?;
        } else if file_type.is_file() {
            out.push((rel, false));
        }
    }

    Ok(())
}

#[allow(dead_code)]
fn path_to_posix(path: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path in shard: {}", path.display()))?;
                parts.push(s);
            }
            _ => bail!("invalid relative shard path: {}", path.display()),
        }
    }
    Ok(parts.join("/"))
}

fn single_matching_wrapper_dir(staging_dir: &Path, shard_id: &str) -> Result<Option<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(staging_dir)? {
        entries.push(entry?);
    }
    if entries.len() == 1 {
        let only = &entries[0];
        let dir_name = only.file_name().to_string_lossy().into_owned();
        if only.path().is_dir()
            && (dir_name == shard_id || normalize_shard_id(&dir_name) == normalize_shard_id(shard_id))
        {
            return Ok(Some(only.path()));
        }
    }
    Ok(None)
}

fn is_non_empty_dir(path: &Path) -> Result<bool> {
    if !path.is_dir() {
        return Ok(false);
    }
    Ok(fs::read_dir(path)?.next().is_some())
}

fn validate_framework_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        bail!("framework name cannot be empty");
    }
    let valid_start = trimmed
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    let valid_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid_start || !valid_chars {
        bail!(
            "invalid framework name '{raw}': must start with a letter/digit and contain only letters, digits, '-' or '_'"
        );
    }
    Ok(trimmed)
}

fn normalize_framework_version(raw: &str) -> Result<(String, Option<String>)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);

    if stripped.is_empty() {
        bail!("framework version cannot be empty");
    }
    if stripped.starts_with('.') || stripped.ends_with('.') || stripped.contains("..") {
        bail!("invalid framework version '{raw}'");
    }
    if !stripped
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
    {
        bail!(
            "invalid framework version '{raw}': contains unsupported characters"
        );
    }

    let parts: Vec<&str> = stripped.split('.').collect();
    if parts.len() >= 2
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[1].bytes().all(|b| b.is_ascii_digit())
    {
        let normalized = format!("{}.{}", parts[0], parts[1]);
        let raw_opt = if stripped != normalized {
            Some(stripped.to_owned())
        } else {
            None
        };
        return Ok((normalized, raw_opt));
    }

    Ok((stripped.to_ascii_lowercase(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sisu-shards-{label}-{}-{}",
            std::process::id(),
            STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalizes_framework_versions_and_generates_canonical_shard_ids() {
        let fw = FrameworkSpec::new("Pydantic", "v2.14.4").unwrap();
        assert_eq!(fw.name, "pydantic");
        assert_eq!(fw.version, "2.14");
        assert_eq!(fw.raw_version.as_deref(), Some("2.14.4"));
        assert_eq!(fw.shard_id(Language::Python), "python_pydantic_2_14");

        let parsed_at = FrameworkSpec::parse("threejs@0.168.1").unwrap();
        assert_eq!(parsed_at.name, "threejs");
        assert_eq!(parsed_at.version, "0.168");
        assert_eq!(
            parsed_at.shard_id(Language::TypeScript),
            "typescript_threejs_0_168"
        );

        let parsed_eq = FrameworkSpec::parse("axum==0.8").unwrap();
        assert_eq!(parsed_eq.shard_id(Language::Rust), "rust_axum_0_8");
        assert_eq!(parsed_eq.raw_version, None);

        assert!(FrameworkSpec::new("../evil", "1.0").is_err());
        assert!(FrameworkSpec::new("pydantic", "../1.0").is_err());
        assert!(FrameworkSpec::new("", "1.0").is_err());
        assert!(FrameworkSpec::parse("pydantic").is_err());
    }

    #[test]
    fn packs_and_unpacks_only_the_needed_framework_shard() {
        let root = temp_dir("selective");
        let global_shards = root.join("global-shards");
        let project_dir = root.join("my-project");
        fs::create_dir_all(&global_shards).unwrap();
        fs::create_dir_all(&project_dir).unwrap();

        // Build 3 distinct compressed .tar.zst shards in the global store.
        let pydantic_src = root.join("src-pydantic");
        fs::create_dir_all(pydantic_src.join("index/segments")).unwrap();
        fs::write(pydantic_src.join("meta.json"), r#"{"framework":"pydantic","version":"2.14"}"#)
            .unwrap();
        fs::write(
            pydantic_src.join("index/segments/001.bin"),
            "tantivy-segment-pydantic-2.14",
        )
        .unwrap();
        let written = pack_shard_archive(
            &pydantic_src,
            &global_shards.join("python_pydantic_2_14.tar.zst"),
        )
        .unwrap();
        assert_eq!(written, 2);

        let fastapi_src = root.join("src-fastapi");
        fs::create_dir_all(&fastapi_src).unwrap();
        fs::write(fastapi_src.join("meta.json"), r#"{"framework":"fastapi"}"#).unwrap();
        pack_shard_archive(
            &fastapi_src,
            &global_shards.join("python_fastapi_0_115.tar.zst"),
        )
        .unwrap();

        // Also test the nested `<lang>/<framework>/<version>.tar.zst` layout.
        let threejs_src = root.join("src-threejs");
        fs::create_dir_all(&threejs_src).unwrap();
        fs::write(threejs_src.join("meta.json"), r#"{"framework":"threejs"}"#).unwrap();
        pack_shard_archive(
            &threejs_src,
            &global_shards.join("typescript/threejs/0.168.tar.zst"),
        )
        .unwrap();

        // Request ONLY python + pydantic 2.14.4 -> normalized to python_pydantic_2_14.
        let fw = FrameworkSpec::new("pydantic", "2.14.4").unwrap();
        let status = ensure_project_shard(
            &project_dir,
            Language::Python,
            Some(&fw),
            std::slice::from_ref(&global_shards),
        )
        .unwrap();

        match status {
            ShardUnpackStatus::Unpacked {
                shard_id,
                target_dir,
                files_extracted,
                ..
            } => {
                assert_eq!(shard_id, "python_pydantic_2_14");
                assert_eq!(files_extracted, 2);
                assert_eq!(
                    fs::read_to_string(target_dir.join("meta.json")).unwrap(),
                    r#"{"framework":"pydantic","version":"2.14"}"#
                );
                assert_eq!(
                    fs::read_to_string(target_dir.join("index/segments/001.bin")).unwrap(),
                    "tantivy-segment-pydantic-2.14"
                );
            }
            other => panic!("expected Unpacked status, got {other:?}"),
        }

        // Verify ONLY the requested shard was unpacked (not fastapi, not threejs).
        assert_eq!(
            list_unpacked_shards(&project_dir).unwrap(),
            vec!["python_pydantic_2_14".to_owned()]
        );

        // Re-running is idempotent and reuses the already-unpacked shard.
        let second = ensure_project_shard(
            &project_dir,
            Language::Python,
            Some(&fw),
            std::slice::from_ref(&global_shards),
        )
        .unwrap();
        assert!(matches!(
            second,
            ShardUnpackStatus::AlreadyUnpacked { ref shard_id, .. }
            if shard_id == "python_pydantic_2_14"
        ));

        // Verify nested layout discovery works for TypeScript + Three.js 0.168.
        let ts_project = root.join("ts-project");
        fs::create_dir_all(&ts_project).unwrap();
        let threejs = FrameworkSpec::new("threejs", "0.168.0").unwrap();
        let ts_status = ensure_project_shard(
            &ts_project,
            Language::TypeScript,
            Some(&threejs),
            std::slice::from_ref(&global_shards),
        )
        .unwrap();
        assert!(matches!(
            ts_status,
            ShardUnpackStatus::Unpacked { ref shard_id, .. }
            if shard_id == "typescript_threejs_0_168"
        ));
        assert_eq!(
            list_unpacked_shards(&ts_project).unwrap(),
            vec!["typescript_threejs_0_168".to_owned()]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unwraps_single_top_level_shard_wrapper_directory() {
        let root = temp_dir("unwrap");
        let src = root.join("wrapped");
        fs::create_dir_all(src.join("rust_axum_0_8/snippets")).unwrap();
        fs::write(src.join("rust_axum_0_8/snippets/router.json"), "{}").unwrap();

        let archive = root.join("rust_axum_0_8.tar.zst");
        pack_shard_archive(&src, &archive).unwrap();

        let target = root.join("out/.sisu/shards/rust_axum_0_8");
        let count = unpack_shard_archive(&archive, &target, "rust_axum_0_8").unwrap();
        assert_eq!(count, 1);
        assert!(target.join("snippets/router.json").is_file());
        assert!(!target.join("rust_axum_0_8").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_path_traversal_and_symlinks_in_malicious_archives() {
        let root = temp_dir("security");
        let evil_archive = root.join("evil-traversal.tar.zst");
        {
            let file = File::create(&evil_archive).unwrap();
            let mut enc = zstd::stream::Encoder::new(file, 1).unwrap();
            let payload = b"pwned";
            write_raw_ustar_header(&mut enc, b"", b"../escape.txt", payload.len() as u64, b'0', 0o644)
                .unwrap();
            enc.write_all(payload).unwrap();
            enc.write_all(&[0u8; TAR_BLOCK_SIZE][..padding_for(payload.len() as u64)])
                .unwrap();
            enc.write_all(&[0u8; TAR_BLOCK_SIZE * 2]).unwrap();
            enc.finish().unwrap();
        }

        let target = root.join("project/.sisu/shards/python_pydantic_2_14");
        let err = unpack_shard_archive(&evil_archive, &target, "python_pydantic_2_14")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("path traversal") || err.contains("failed to extract"),
            "unexpected error: {err}"
        );
        assert!(!root.join("project/.sisu/shards/escape.txt").exists());
        assert!(!target.exists());

        // Also reject symlink entries.
        let symlink_archive = root.join("evil-symlink.tar.zst");
        {
            let file = File::create(&symlink_archive).unwrap();
            let mut enc = zstd::stream::Encoder::new(file, 1).unwrap();
            write_raw_ustar_header(&mut enc, b"", b"link.txt", 0, b'2', 0o777).unwrap();
            enc.write_all(&[0u8; TAR_BLOCK_SIZE * 2]).unwrap();
            enc.finish().unwrap();
        }
        assert!(unpack_shard_archive(&symlink_archive, &target, "python_pydantic_2_14").is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_long_paths_and_interoperates_with_system_tar() {
        let root = temp_dir("interop");
        let src = root.join("long-src");
        let deep_rel = "very_long_directory_segment_one/very_long_directory_segment_two/very_long_directory_segment_three/snippet_record_file.json";
        assert!(deep_rel.len() > 100);
        fs::create_dir_all(src.join(Path::new(deep_rel).parent().unwrap())).unwrap();
        fs::write(src.join(deep_rel), r#"{"ok":true}"#).unwrap();

        let archive = root.join("long.tar.zst");
        pack_shard_archive(&src, &archive).unwrap();

        let unpacked = root.join("unpacked/python_pydantic_2_14");
        let count = unpack_shard_archive(&archive, &unpacked, "python_pydantic_2_14").unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(unpacked.join(deep_rel)).unwrap(),
            r#"{"ok":true}"#
        );

        // Interoperability check with system `tar` if installed on the host.
        if let Ok(tar_out) = std::process::Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["-cf", "-", "-C"])
            .arg(&src)
            .arg(".")
            .output()
        {
            if tar_out.status.success() {
                let sys_archive = root.join("from-system-tar.tar.zst");
                let compressed = zstd::encode_all(tar_out.stdout.as_slice(), 1).unwrap();
                fs::write(&sys_archive, compressed).unwrap();

                let sys_unpacked = root.join("from-sys/python_pydantic_2_14");
                let extracted =
                    unpack_shard_archive(&sys_archive, &sys_unpacked, "python_pydantic_2_14")
                        .unwrap();
                assert_eq!(extracted, 1);
                assert_eq!(
                    fs::read_to_string(sys_unpacked.join(deep_rel)).unwrap(),
                    r#"{"ok":true}"#
                );
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reports_missing_archive_and_errors_in_strict_mode() {
        let root = temp_dir("missing-strict");
        let empty_store = root.join("empty-shards");
        let project_dir = root.join("proj");
        fs::create_dir_all(&empty_store).unwrap();
        fs::create_dir_all(&project_dir).unwrap();

        let fw = FrameworkSpec::new("fastapi", "0.115.6").unwrap();

        // NotRequested status helpers
        let none_status =
            ensure_project_shard(&project_dir, Language::Python, None, std::slice::from_ref(&empty_store))
                .unwrap();
        assert_eq!(none_status.shard_id(), None);
        assert_eq!(none_status.unpacked_dir(), None);
        assert!(none_status.is_ready());

        // MissingArchive status helpers
        let missing = ensure_project_shard(
            &project_dir,
            Language::Python,
            Some(&fw),
            std::slice::from_ref(&empty_store),
        )
        .unwrap();
        assert_eq!(missing.shard_id(), Some("python_fastapi_0_115"));
        assert_eq!(missing.unpacked_dir(), None);
        assert!(!missing.is_ready());

        // Strict variant returns Err when archive is absent.
        let strict_err = ensure_project_shard_strict(
            &project_dir,
            Language::Python,
            &fw,
            std::slice::from_ref(&empty_store),
        )
        .unwrap_err()
        .to_string();
        assert!(strict_err.contains("python_fastapi_0_115"));

        // Once archive is present, strict mode succeeds and returns target dir.
        let src = root.join("fastapi-src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("meta.json"), "{}").unwrap();
        pack_shard_archive(&src, &empty_store.join("python_fastapi_0_115.tar.zst")).unwrap();

        let unpacked_dir = ensure_project_shard_strict(
            &project_dir,
            Language::Python,
            &fw,
            std::slice::from_ref(&empty_store),
        )
        .unwrap();
        assert_eq!(
            unpacked_dir,
            project_dir.join(".sisu/shards/python_fastapi_0_115")
        );
        assert!(unpacked_dir.join("meta.json").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn matches_detected_dependencies_dynamically_with_matched_and_unmatched_statuses() {
        let root = temp_dir("dynamic-match");
        let store = root.join("shard-store");
        let project_dir = root.join("py-app");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&project_dir).unwrap();

        // Populate store with 3 archives (different versions + another language).
        let mk_archive = |label: &str, rel_archive: &str| {
            let src = root.join(format!("src-{label}"));
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("meta.json"), format!(r#"{{"pack":"{label}"}}"#)).unwrap();
            pack_shard_archive(&src, &store.join(rel_archive)).unwrap();
        };
        mk_archive("pydantic-2.14", "python_pydantic_2_14.tar.zst");
        mk_archive("httpx-0.27", "python/httpx/0.27.tar.zst");
        mk_archive("httpx-0.28", "python/httpx/0.28.tar.zst");
        mk_archive("axum-0.8", "rust_axum_0_8.tar.zst");

        let deps = vec![
            DetectedDependency {
                name: "pydantic".to_owned(),
                version: Some("2.14.4".to_owned()),
                source_file: "requirements.txt".to_owned(),
            },
            DetectedDependency {
                name: "httpx".to_owned(),
                version: None, // unpinned -> picks highest available (0.28)
                source_file: "requirements.txt".to_owned(),
            },
            DetectedDependency {
                name: "requests".to_owned(),
                version: Some("2.32.0".to_owned()), // missing shard -> Unmatched warning
                source_file: "requirements.txt".to_owned(),
            },
        ];

        let (matches, unpacked) = ensure_detected_project_shards(
            &project_dir,
            Language::Python,
            &deps,
            std::slice::from_ref(&store),
        )
        .unwrap();

        assert_eq!(matches.len(), 3);
        assert_eq!(
            matches[0].outcome,
            ShardMatchOutcome::Matched("python_pydantic_2_14".to_owned())
        );
        assert_eq!(
            matches[1].outcome,
            ShardMatchOutcome::Matched("python_httpx_0_28".to_owned())
        );
        assert!(matches!(matches[2].outcome, ShardMatchOutcome::Unmatched(ref w) if w.contains("requests")));

        // Only matched Python shards were unpacked; Rust axum & older httpx 0.27 were NOT.
        assert_eq!(unpacked.len(), 2);
        assert_eq!(
            list_unpacked_shards(&project_dir).unwrap(),
            vec![
                "python_httpx_0_28".to_owned(),
                "python_pydantic_2_14".to_owned()
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn build_pax_record(key: &str, value: &[u8]) -> Vec<u8> {
        // Compute self-referential POSIX PAX byte length: `<len> <key>=<value>\n`.
        let body_len = 1 + key.len() + 1 + value.len() + 1;
        let mut digits = 1usize;
        loop {
            let total = digits + body_len;
            let actual_digits = total.to_string().len();
            if actual_digits == digits {
                let mut rec = Vec::with_capacity(total);
                rec.extend_from_slice(total.to_string().as_bytes());
                rec.push(b' ');
                rec.extend_from_slice(key.as_bytes());
                rec.push(b'=');
                rec.extend_from_slice(value);
                rec.push(b'\n');
                assert_eq!(rec.len(), total);
                return rec;
            }
            digits = actual_digits;
        }
    }

    #[test]
    fn unpacks_pax_archive_with_binary_macos_bsdtar_xattr_and_validates_pax_integrity() {
        let root = temp_dir("pax-xattr");
        fs::create_dir_all(&root).unwrap();

        // 1. Synthetic PAX archive containing raw binary non-UTF-8
        // `SCHILY.xattr.com.apple.provenance` (including embedded newline + 0xFF/0xFE/0x00)
        // alongside valid `path` and `size` PAX records.
        let payload = br#"{"pack_id":"python_demo_1_0"}"#;
        let mut pax_bytes = Vec::new();
        pax_bytes.extend_from_slice(&build_pax_record(
            "SCHILY.xattr.com.apple.provenance",
            &[0x01, 0x02, 0xff, 0xfe, 0x00, b'\n', 0x80, 0xde, 0xad, 0xbe, 0xef],
        ));
        pax_bytes.extend_from_slice(&build_pax_record(
            "LIBARCHIVE.xattr.com.apple.macl",
            &[0xc3, 0x28, 0xa0, 0xa1, 0x00, 0x01],
        ));
        pax_bytes.extend_from_slice(&build_pax_record("path", b"nested/pack_meta.json"));
        pax_bytes.extend_from_slice(&build_pax_record("size", payload.len().to_string().as_bytes()));

        let archive_path = root.join("python_demo_1_0.tar.zst");
        {
            let file = File::create(&archive_path).unwrap();
            let mut enc = zstd::stream::Encoder::new(BufWriter::new(file), 3).unwrap();
            write_raw_ustar_header(
                &mut enc,
                b"",
                b"PaxHeaders.0/pack_meta.json",
                pax_bytes.len() as u64,
                b'x',
                0o644,
            )
            .unwrap();
            enc.write_all(&pax_bytes).unwrap();
            let pax_pad = padding_for(pax_bytes.len() as u64);
            if pax_pad > 0 {
                enc.write_all(&[0u8; TAR_BLOCK_SIZE][..pax_pad]).unwrap();
            }

            // Regular file header with 0 size (overridden by PAX `size`) and truncated name (overridden by PAX `path`).
            write_raw_ustar_header(&mut enc, b"", b"placeholder.json", 0, b'0', 0o644).unwrap();
            enc.write_all(payload).unwrap();
            let pad = padding_for(payload.len() as u64);
            if pad > 0 {
                enc.write_all(&[0u8; TAR_BLOCK_SIZE][..pad]).unwrap();
            }

            enc.write_all(&[0u8; TAR_BLOCK_SIZE * 2]).unwrap();
            let mut w = enc.finish().unwrap();
            w.flush().unwrap();
        }

        let target_dir = root.join("unpacked-synthetic");
        let extracted = unpack_shard_archive(&archive_path, &target_dir, "python_demo_1_0").unwrap();
        assert_eq!(extracted, 1);
        assert_eq!(
            fs::read(target_dir.join("nested/pack_meta.json")).unwrap(),
            payload
        );

        // 2. Corrupt PAX length or invalid UTF-8 in supported `path` field must still be rejected.
        let truncated_pax = b"99 path=short.txt\n";
        assert!(parse_pax_records(truncated_pax).is_err());
        let bad_utf8_path = build_pax_record("path", &[0xff, 0xfe]);
        assert!(parse_pax_records(&bad_utf8_path).is_err());
        let bad_size = build_pax_record("size", b"not-a-number");
        assert!(parse_pax_records(&bad_size).is_err());

        // 3. On macOS, verify real `bsdtar` archive with a binary xattr unpacks cleanly.
        #[cfg(target_os = "macos")]
        {
            use std::process::Command;

            let src_dir = root.join("bsdtar-src");
            fs::create_dir_all(&src_dir).unwrap();
            let meta_file = src_dir.join("pack_meta.json");
            fs::write(&meta_file, payload).unwrap();

            // Attach a raw binary (non-UTF-8) xattr so bsdtar emits `SCHILY.xattr.*` in PAX.
            let _ = Command::new("xattr")
                .args(["-wx", "com.apple.sisu.testbin", "0102fffe0080deadbeef"])
                .arg(&meta_file)
                .status();

            let tar_out = Command::new("/usr/bin/tar")
                .args(["--format", "pax", "-cf", "-", "-C"])
                .arg(&src_dir)
                .arg("pack_meta.json")
                .output()
                .unwrap();
            assert!(
                tar_out.status.success(),
                "bsdtar failed: {}",
                String::from_utf8_lossy(&tar_out.stderr)
            );
            // Confirm bsdtar actually emitted a PAX xattr header on macOS.
            let has_xattr_header = tar_out
                .stdout
                .windows(b"SCHILY.xattr.".len())
                .any(|w| w == b"SCHILY.xattr.")
                || tar_out
                    .stdout
                    .windows(b"LIBARCHIVE.xattr.".len())
                    .any(|w| w == b"LIBARCHIVE.xattr.");
            assert!(has_xattr_header, "expected bsdtar PAX header to include xattr metadata");

            let bsdtar_zst = root.join("python_bsdtar_1_0.tar.zst");
            {
                let f = File::create(&bsdtar_zst).unwrap();
                let mut enc = zstd::stream::Encoder::new(BufWriter::new(f), 3).unwrap();
                enc.write_all(&tar_out.stdout).unwrap();
                let mut w = enc.finish().unwrap();
                w.flush().unwrap();
            }

            let bsdtar_unpacked = root.join("unpacked-bsdtar");
            let count =
                unpack_shard_archive(&bsdtar_zst, &bsdtar_unpacked, "python_bsdtar_1_0").unwrap();
            assert!(count >= 1);
            assert_eq!(
                fs::read(bsdtar_unpacked.join("pack_meta.json")).unwrap(),
                payload
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}

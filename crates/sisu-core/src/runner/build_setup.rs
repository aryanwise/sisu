//! Project-local dependency setup for Build. All tool invocations use fixed argument layouts.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use toml_edit::DocumentMut;

use super::executor::{augmented_path, command_output, resolve_program};
use super::{CommandRunner, DependencyInstaller, PackageEcosystem};

const MANAGED_PYTHON: &str = "requirements-sisu.txt";
const MANAGED_HEADER: &str = "# Managed by Sisu Build.\n";

type Progress<'a> = dyn FnMut(&str) -> Result<(), String> + Send + 'a;
type ManifestStamp = Vec<Option<[u8; 32]>>;

pub(crate) struct BuildEnvironment {
    ecosystem: Option<PackageEcosystem>,
    synced: Option<ManifestStamp>,
    prepared: BTreeSet<String>,
}

impl BuildEnvironment {
    pub(crate) fn new(workspace: &Path, language: &str) -> Self {
        let ecosystem = match language.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(PackageEcosystem::Cargo),
            "python" | "python3" | "py" => Some(PackageEcosystem::PythonUv),
            "typescript" | "javascript" | "ts" | "js" => Some(PackageEcosystem::Npm),
            _ if workspace.join("Cargo.toml").is_file() => Some(PackageEcosystem::Cargo),
            _ if ["pyproject.toml", "requirements.txt"]
                .iter()
                .any(|path| workspace.join(path).is_file()) =>
            {
                Some(PackageEcosystem::PythonUv)
            }
            _ if workspace.join("package.json").is_file() => Some(PackageEcosystem::Npm),
            _ => None,
        };
        Self {
            ecosystem,
            synced: None,
            prepared: BTreeSet::new(),
        }
    }

    pub(crate) fn is_python(&self) -> bool {
        self.ecosystem == Some(PackageEcosystem::PythonUv)
    }

    pub(crate) fn tracked_paths(&self) -> &'static [&'static str] {
        match self.ecosystem {
            Some(PackageEcosystem::Cargo) => &["Cargo.toml", "Cargo.lock"],
            Some(PackageEcosystem::PythonUv) => &[MANAGED_PYTHON],
            Some(PackageEcosystem::Npm) => {
                &["package.json", "package-lock.json", "npm-shrinkwrap.json"]
            }
            None => &[],
        }
    }

    fn manifest_stamp(&self, workspace: &Path) -> Result<ManifestStamp, String> {
        let paths: &[&str] = match self.ecosystem {
            Some(PackageEcosystem::Cargo) => &["Cargo.toml", "Cargo.lock"],
            Some(PackageEcosystem::PythonUv) => &[
                "pyproject.toml",
                "requirements.txt",
                "requirements-dev.txt",
                MANAGED_PYTHON,
            ],
            Some(PackageEcosystem::Npm) => {
                &["package.json", "package-lock.json", "npm-shrinkwrap.json"]
            }
            None => &[],
        };
        paths
            .iter()
            .map(|name| {
                read_manifest(&workspace.join(name))
                    .map(|file| file.map(|file| Sha256::digest(file.as_bytes()).into()))
            })
            .collect()
    }

    pub(crate) fn may_update_tracked_paths(
        &self,
        runner: &CommandRunner,
        workspace: &Path,
        specifications: &[String],
        allow_install: bool,
    ) -> bool {
        if !allow_install {
            return false;
        }
        let requested = self.fresh_requests(specifications);
        if requested.is_empty()
            && self
                .manifest_stamp(workspace)
                .is_ok_and(|now| self.synced.as_ref() == Some(&now))
        {
            return false;
        }
        match self.ecosystem {
            Some(PackageEcosystem::Cargo) => {
                !requested.is_empty()
                    || parse_toml(&workspace.join("Cargo.toml"))
                        .is_ok_and(|doc| doc.as_ref().is_some_and(rust_dependencies))
            }
            Some(PackageEcosystem::PythonUv) => !requested.is_empty(),
            Some(PackageEcosystem::Npm) => {
                node_install_args(runner, workspace, &requested).is_ok_and(|args| args.is_some())
            }
            None => false,
        }
    }

    fn fresh_requests(&self, specifications: &[String]) -> BTreeSet<String> {
        specifications
            .iter()
            .filter(|spec| !self.prepared.contains(*spec))
            .cloned()
            .collect()
    }

    pub(crate) async fn prepare(
        &mut self,
        runner: &CommandRunner,
        workspace: &Path,
        specifications: &[String],
        allow_install: bool,
        mut observe: impl FnMut(&str) -> Result<(), String> + Send,
    ) -> Result<(), String> {
        self.validate(runner, specifications, allow_install)?;
        if !allow_install {
            return Ok(());
        }
        let Some(ecosystem) = self.ecosystem else {
            return Ok(());
        };

        let requested = self.fresh_requests(specifications);
        let manifest = self.manifest_stamp(workspace)?;
        if self.synced.as_ref() == Some(&manifest) && requested.is_empty() {
            return Ok(());
        }

        match ecosystem {
            PackageEcosystem::PythonUv => {
                prepare_python(runner, workspace, &requested, &mut observe).await?
            }
            PackageEcosystem::Cargo => {
                prepare_rust(runner, workspace, &requested, &mut observe).await?
            }
            PackageEcosystem::Npm => {
                prepare_node(runner, workspace, &requested, &mut observe).await?
            }
        }
        self.prepared.extend(requested);
        self.synced = Some(self.manifest_stamp(workspace)?);
        Ok(())
    }

    pub(crate) fn validate(
        &self,
        runner: &CommandRunner,
        specifications: &[String],
        allow_install: bool,
    ) -> Result<(), String> {
        if specifications.is_empty() {
            return Ok(());
        }
        if !allow_install {
            return Err(format!(
                "Dependency installation is disabled for this workspace. Requested: {}",
                specifications.join(", ")
            ));
        }
        let ecosystem = self.ecosystem.ok_or(
            "Automatic dependency setup supports Rust, Python, and TypeScript workspaces.",
        )?;
        for spec in specifications {
            let package = if self.is_python() {
                python_spec(spec)?.0
            } else {
                spec
            };
            runner
                .installer
                .allowlisted_command(ecosystem, package)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

pub(crate) fn python_pytest_requested(specifications: &[String]) -> bool {
    specifications.iter().any(|spec| {
        python_spec(spec).is_ok_and(|(package, _)| package.eq_ignore_ascii_case("pytest"))
    })
}

fn python_spec(spec: &str) -> Result<(&str, &str), String> {
    let (name, constraints) =
        spec.split_at(spec.find(['<', '>', '=', '!', '~']).unwrap_or(spec.len()));
    DependencyInstaller::validate_package_name(PackageEcosystem::PythonUv, name)
        .map_err(|error| error.to_string())?;
    static CONSTRAINT: OnceLock<Regex> = OnceLock::new();
    let simple = CONSTRAINT.get_or_init(|| {
        Regex::new(r"^(~=|==|!=|<=|>=|<|>)[0-9][A-Za-z0-9.+_*-]*$")
            .expect("valid version constraint regex")
    });
    if !constraints.is_empty()
        && !constraints
            .split(',')
            .all(|version| simple.is_match(version))
    {
        return Err(format!(
            "Invalid Python requirement '{spec}'. Use a registry name with optional version comparisons, such as pydantic>=2,<3."
        ));
    }
    Ok((name, constraints))
}

fn canonical_python_name(name: &str) -> String {
    let mut normalized = String::new();
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !normalized.ends_with('-') {
                normalized.push('-');
            }
        } else {
            normalized.push(ch.to_ascii_lowercase());
        }
    }
    normalized
}

#[derive(Default)]
struct PythonRequirements(BTreeMap<String, BTreeSet<String>>);

impl PythonRequirements {
    fn add(&mut self, spec: &str) -> Result<(), String> {
        let (name, constraints) = python_spec(spec)?;
        let versions = self.0.entry(canonical_python_name(name)).or_default();
        if !constraints.is_empty() {
            versions.extend(constraints.split(',').map(str::to_owned));
        }
        Ok(())
    }

    fn read_lines(&mut self, file: &str, text: &str) -> Result<(), String> {
        for (index, line) in text.lines().enumerate() {
            let spec = line.split('#').next().unwrap_or_default().trim();
            if !spec.is_empty() {
                self.add(spec)
                    .map_err(|error| format!("{file}:{}: {error}", index + 1))?;
            }
        }
        Ok(())
    }

    fn arguments(&self) -> impl Iterator<Item = String> + '_ {
        self.0.iter().map(|(name, versions)| {
            format!(
                "{name}{}",
                versions.iter().cloned().collect::<Vec<_>>().join(",")
            )
        })
    }
}

fn add_python_array(
    result: &mut PythonRequirements,
    dependencies: &toml_edit::Item,
) -> Result<(), String> {
    if let Some(array) = dependencies.as_array() {
        for item in array {
            let requirement = item
                .as_str()
                .ok_or("Build expects string requirements in pyproject.toml.")?;
            result
                .add(requirement)
                .map_err(|error| format!("pyproject.toml: {error}"))?;
        }
    }
    Ok(())
}

async fn prepare_python(
    runner: &CommandRunner,
    workspace: &Path,
    requested: &BTreeSet<String>,
    observe: &mut Progress<'_>,
) -> Result<(), String> {
    let managed_path = workspace.join(MANAGED_PYTHON);
    let previous = read_manifest(&managed_path)?;
    let mut managed = PythonRequirements::default();
    if let Some(previous) = &previous {
        if !previous.starts_with(MANAGED_HEADER) {
            return Err(format!(
                "Cannot update {MANAGED_PYTHON} because it was not created by Sisu Build."
            ));
        }
        managed.read_lines(MANAGED_PYTHON, previous)?;
    }
    for requirement in requested {
        managed.add(requirement)?;
    }

    let mut active = PythonRequirements::default();
    for file in ["requirements.txt", "requirements-dev.txt"] {
        if let Some(contents) = read_manifest(&workspace.join(file))? {
            active.read_lines(file, &contents)?;
        }
    }
    if let Some(document) = parse_toml(&workspace.join("pyproject.toml"))? {
        if let Some(project) = document.get("project") {
            if let Some(dependencies) = project.get("dependencies") {
                add_python_array(&mut active, dependencies)?;
            }
            for group in ["dev", "test"] {
                if let Some(dependencies) = project
                    .get("optional-dependencies")
                    .and_then(|item| item.get(group))
                {
                    add_python_array(&mut active, dependencies)?;
                }
            }
        }
        for group in ["dev", "test"] {
            if let Some(dependencies) = document
                .get("dependency-groups")
                .and_then(|item| item.get(group))
            {
                add_python_array(&mut active, dependencies)?;
            }
        }
    }
    for spec in managed.arguments() {
        active.add(&spec)?;
    }
    if active.0.is_empty() {
        return Ok(());
    }
    for name in active.0.keys() {
        runner
            .installer
            .allowlisted_command(PackageEcosystem::PythonUv, name)
            .map_err(|error| error.to_string())?;
    }

    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("Cannot resolve workspace {}: {error}", workspace.display()))?;
    validate_directory(&workspace.join(".venv"))?;
    #[cfg(windows)]
    let (system_python, subdir, program) = ("python", "Scripts", "python.exe");
    #[cfg(not(windows))]
    let (system_python, subdir, program) = ("python3", "bin", "python");
    let venv = workspace.join(".venv");
    validate_directory(&venv.join(subdir))?;
    let python = venv.join(subdir).join(program);
    let profile = venv.join("pyvenv.cfg");
    let has_profile = read_manifest(&profile)?.is_some();
    if !python.is_file() || !has_profile {
        let mut command = setup_command(runner, &workspace, system_python);
        command.args(["-I", "-m", "venv", ".venv"]);
        run_setup(
            command,
            &format!("{system_python} -I -m venv .venv"),
            runner,
            observe,
        )
        .await?;
    }
    if !python.is_file() || read_manifest(&profile)?.is_none() {
        return Err(format!(
            "Python did not create an environment at {}.",
            venv.display()
        ));
    }
    let mut command = setup_command(runner, &workspace, &python);
    for setting in [
        "PYTHONHOME",
        "PYTHONPATH",
        "PIP_TARGET",
        "PIP_PREFIX",
        "PIP_ROOT",
        "PIP_USER",
    ] {
        command.env_remove(setting);
    }
    let active_args: Vec<_> = active.arguments().collect();
    command
        .args([
            "-I",
            "-m",
            "pip",
            "--disable-pip-version-check",
            "--require-virtualenv",
            "install",
            "--no-input",
        ])
        .args(&active_args);
    run_setup(
        command,
        &format!(
            "Install Python dependencies in .venv ({})",
            active_args.join(", ")
        ),
        runner,
        observe,
    )
    .await?;

    if !requested.is_empty() {
        let next = format!(
            "{MANAGED_HEADER}{}\n",
            managed.arguments().collect::<Vec<_>>().join("\n")
        );
        if previous.as_deref() != Some(&next) {
            atomic_requirements(&managed_path, previous.as_deref(), &next)?;
        }
    }
    Ok(())
}

async fn prepare_rust(
    runner: &CommandRunner,
    workspace: &Path,
    requested: &BTreeSet<String>,
    observe: &mut Progress<'_>,
) -> Result<(), String> {
    let Some(document) = parse_toml(&workspace.join("Cargo.toml"))? else {
        return if requested.is_empty() {
            Ok(())
        } else {
            Err(
                "Cargo.toml is required to add Rust dependencies. Create a Rust starter first."
                    .into(),
            )
        };
    };
    if requested.is_empty() && !rust_dependencies(&document) {
        return Ok(());
    }
    read_manifest(&workspace.join("Cargo.lock"))?;
    let fresh: Vec<_> = requested
        .iter()
        .filter(|name| {
            !["dependencies", "dev-dependencies", "build-dependencies"]
                .iter()
                .any(|table| {
                    document
                        .get(table)
                        .and_then(|item| item.get(name.as_str()))
                        .is_some()
                })
        })
        .collect();
    if !fresh.is_empty() {
        let mut command = setup_command(runner, workspace, "cargo");
        command.arg("add").args(&fresh);
        run_setup(
            command,
            &format!(
                "Cargo add {}",
                fresh
                    .iter()
                    .map(|spec| spec.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            runner,
            observe,
        )
        .await?;
    }
    let mut command = setup_command(runner, workspace, "cargo");
    command.arg("fetch");
    run_setup(command, "cargo fetch", runner, observe).await
}

fn rust_dependencies(document: &DocumentMut) -> bool {
    fn declared(item: &toml_edit::Item) -> bool {
        ["dependencies", "dev-dependencies", "build-dependencies"]
            .iter()
            .filter_map(|name| item.get(name).and_then(toml_edit::Item::as_table_like))
            .any(|table| !table.is_empty())
    }
    declared(document.as_item())
        || document.get("workspace").is_some_and(declared)
        || document
            .get("target")
            .and_then(toml_edit::Item::as_table_like)
            .is_some_and(|targets| targets.iter().any(|(_, target)| declared(target)))
}

fn node_install_args<'a>(
    runner: &CommandRunner,
    workspace: &Path,
    requested: &'a BTreeSet<String>,
) -> Result<Option<Vec<&'a str>>, String> {
    let Some(package) = read_manifest(&workspace.join("package.json"))? else {
        return if requested.is_empty() {
            Ok(None)
        } else {
            Err("package.json is required to add TypeScript or JavaScript dependencies. Create a TypeScript starter first.".into())
        };
    };
    let manifest: Value = serde_json::from_str(&package)
        .map_err(|error| format!("Cannot read package.json: {error}"))?;
    let declared: BTreeSet<_> = ["dependencies", "devDependencies"]
        .iter()
        .filter_map(|field| manifest.get(field).and_then(Value::as_object))
        .flat_map(|packages| packages.keys())
        .collect();
    let fresh: Vec<_> = requested
        .iter()
        .filter(|name| !declared.contains(name))
        .map(String::as_str)
        .collect();
    let mut needs_install = false;
    for name in declared {
        DependencyInstaller::validate_package_name(PackageEcosystem::Npm, name)
            .map_err(|error| error.to_string())?;
        if !workspace
            .join("node_modules")
            .join(name)
            .join("package.json")
            .is_file()
            && !(name == "typescript" && tool_available(runner, workspace, "tsc"))
        {
            needs_install = true;
        }
    }
    Ok((!fresh.is_empty() || needs_install).then_some(fresh))
}

async fn prepare_node(
    runner: &CommandRunner,
    workspace: &Path,
    requested: &BTreeSet<String>,
    observe: &mut Progress<'_>,
) -> Result<(), String> {
    let Some(fresh) = node_install_args(runner, workspace, requested)? else {
        return Ok(());
    };
    validate_directory(&workspace.join("node_modules"))?;
    for file in ["package-lock.json", "npm-shrinkwrap.json"] {
        read_manifest(&workspace.join(file))?;
    }
    let mut command = setup_command(runner, workspace, "npm");
    command
        .args([
            "install",
            "--global=false",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
        ])
        .args(&fresh);
    let label = if fresh.is_empty() {
        "npm install (project dependencies)".into()
    } else {
        format!("npm install {}", fresh.join(" "))
    };
    run_setup(command, &label, runner, observe).await
}

fn tool_available(runner: &CommandRunner, workspace: &Path, name: &str) -> bool {
    let local = resolve_program(workspace, name);
    if local.is_absolute() && local.is_file() {
        return true;
    }
    let path = runner
        .extra_env
        .get("PATH")
        .map(Into::into)
        .or_else(augmented_path);
    path.is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

fn setup_command(runner: &CommandRunner, workspace: &Path, program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let binary = program
        .to_str()
        .and_then(|name| runner.installer.binary_overrides.get(name))
        .map_or(program, OsStr::new);
    let mut command = Command::new(binary);
    command.current_dir(workspace);
    if let Some(path) = augmented_path() {
        command.env("PATH", path);
    }
    command
        .envs(&runner.extra_env)
        .envs(&runner.installer.extra_env);
    command
}

async fn run_setup(
    command: Command,
    label: &str,
    runner: &CommandRunner,
    observe: &mut Progress<'_>,
) -> Result<(), String> {
    observe(label)?;
    let output = command_output(command, label, runner.timeout)
        .await
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let bytes = if output.stderr.is_empty() {
        output.stdout
    } else {
        output.stderr
    };
    let detail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]);
    Err(format!(
        "{label} failed ({}): {}",
        output.status,
        detail.trim()
    ))
}

fn read_manifest(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path)
            .map(Some)
            .map_err(|error| format!("Cannot read {}: {error}", path.display())),
        Ok(_) => Err(format!(
            "{} must be a regular file for dependency setup.",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Cannot inspect {}: {error}", path.display())),
    }
}

fn parse_toml(path: &Path) -> Result<Option<DocumentMut>, String> {
    read_manifest(path)?
        .map(|contents| {
            contents
                .parse()
                .map_err(|error| format!("Cannot parse {}: {error}", path.display()))
        })
        .transpose()
}

fn validate_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "{} must be a local directory for dependency setup.",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Cannot inspect {}: {error}", path.display())),
    }
}

fn atomic_requirements(path: &Path, previous: Option<&str>, next: &str) -> Result<(), String> {
    if read_manifest(path)?.as_deref() != previous {
        return Err(format!(
            "{} changed during installation; Sisu kept that edit.",
            path.display()
        ));
    }
    let write = || -> io::Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(next.as_bytes())?;
        temporary.as_file().sync_all()?;
        if previous.is_some() {
            temporary.persist(path)?;
        } else {
            temporary.persist_noclobber(path)?;
        }
        Ok(())
    };
    write().map_err(|error| {
        format!(
            "Cannot record Python dependencies in {}: {error}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_python_registry_versions_and_rejects_other_install_forms() {
        assert_eq!(
            python_spec("pydantic>=2,<3").unwrap(),
            ("pydantic", ">=2,<3")
        );
        assert_eq!(python_spec("pytest").unwrap(), ("pytest", ""));
        assert!(python_pytest_requested(&["Pytest>=8".into()]));
        for spec in [
            "-r",
            "pkg/../local",
            "pkg @ https://example.com/file",
            "pkg==",
            "pkg[extra]",
            "pkg>=2, --target=/tmp",
        ] {
            assert!(python_spec(spec).is_err(), "accepted {spec}");
        }
        let env = BuildEnvironment::new(Path::new("."), "python");
        assert!(
            env.validate(&CommandRunner::default(), &["pytest".into()], false)
                .is_err()
        );
    }

    #[cfg(unix)]
    fn shim(runner: &mut CommandRunner, workspace: &Path, binary: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        let script = workspace.join(format!("fake-{binary}"));
        fs::write(&script, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        runner
            .installer
            .binary_overrides
            .insert(binary.into(), script.to_str().unwrap().into());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn python_reuses_venv_and_resyncs_after_manifest_edit() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        fs::write(
            workspace.join("pyproject.toml"),
            "[project]\nname = \"test\"\n",
        )
        .unwrap();
        let mut runner = CommandRunner::default();
        shim(
            &mut runner,
            workspace,
            "python3",
            r#"
            test "$*" = '-I -m venv .venv'
            mkdir -p .venv/bin
            touch .venv/pyvenv.cfg
            printf 'created\n' >> setup.log
            cat > .venv/bin/python <<'SH'
#!/bin/sh
printf '%s\n' "$*" >> setup.log
SH
            chmod +x .venv/bin/python
        "#,
        );
        let mut env = BuildEnvironment::new(workspace, "python");
        let deps = ["pydantic>=2,<3".into(), "pytest".into()];
        for _ in 0..2 {
            env.prepare(&runner, workspace, &deps, true, |_| Ok(()))
                .await
                .unwrap();
        }
        let managed = fs::read_to_string(workspace.join(MANAGED_PYTHON)).unwrap();
        assert_eq!(managed, format!("{MANAGED_HEADER}pydantic<3,>=2\npytest\n"));
        fs::write(
            workspace.join("pyproject.toml"),
            "[project]\nname = \"test\"\ndependencies = [\"attrs>=24\"]\n",
        )
        .unwrap();
        env.prepare(&runner, workspace, &[], true, |_| Ok(()))
            .await
            .unwrap();
        let log = fs::read_to_string(workspace.join("setup.log")).unwrap();
        let calls: Vec<_> = log.lines().collect();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], "created");
        assert!(calls[1].ends_with("pydantic<3,>=2 pytest"));
        assert!(calls[2].ends_with("attrs>=24 pydantic<3,>=2 pytest"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetches_newly_declared_rust_dependencies_before_offline_checks() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        let manifest = workspace.join("Cargo.toml");
        let starter = "[package]\nname = \"test\"\nversion = \"0.1.0\"\n";
        fs::write(&manifest, starter).unwrap();
        let mut runner = CommandRunner::default();
        shim(
            &mut runner,
            workspace,
            "cargo",
            "printf '%s\\n' \"$*\" >> setup.log\n",
        );
        let mut env = BuildEnvironment::new(workspace, "rust");
        env.prepare(&runner, workspace, &[], true, |_| Ok(()))
            .await
            .unwrap();
        assert!(!workspace.join("setup.log").exists());
        fs::write(
            &manifest,
            format!("{starter}\n[dependencies]\nserde = \"1\"\n"),
        )
        .unwrap();
        assert!(env.may_update_tracked_paths(&runner, workspace, &[], true));
        for _ in 0..2 {
            env.prepare(&runner, workspace, &[], true, |_| Ok(()))
                .await
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(workspace.join("setup.log")).unwrap(),
            "fetch\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_reuses_an_available_compiler_and_syncs_new_manifest_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        let manifest = workspace.join("package.json");
        fs::write(&manifest, r#"{"devDependencies":{"typescript":"5.9.3"}}"#).unwrap();
        fs::write(workspace.join("tsc"), "").unwrap();
        let mut runner = CommandRunner::default();
        runner
            .extra_env
            .insert("PATH".into(), workspace.to_str().unwrap().into());
        shim(
            &mut runner,
            workspace,
            "npm",
            "printf '%s\\n' \"$*\" >> setup.log\n",
        );
        let mut env = BuildEnvironment::new(workspace, "typescript");
        assert!(!env.may_update_tracked_paths(&runner, workspace, &[], true));
        assert!(!env.may_update_tracked_paths(&runner, workspace, &["typescript".into()], true));
        env.prepare(&runner, workspace, &[], true, |_| Ok(()))
            .await
            .unwrap();
        assert!(!workspace.join("setup.log").exists());
        fs::write(
            &manifest,
            r#"{"dependencies":{"is-number":"7.0.0"},"devDependencies":{"typescript":"5.9.3"}}"#,
        )
        .unwrap();
        assert!(env.may_update_tracked_paths(&runner, workspace, &[], true));
        for _ in 0..2 {
            env.prepare(&runner, workspace, &[], true, |_| Ok(()))
                .await
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(workspace.join("setup.log")).unwrap(),
            "install --global=false --ignore-scripts --no-audit --no-fund\n"
        );
    }
}

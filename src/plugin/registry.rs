//! Plugin discovery, precedence resolution, disabled-state filtering, and command collision rules.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::paths::{self, AppPaths};
use crate::platform::is_shared_library_path;
use crate::plugin::{
    DiscoveredPlugin, PluginCommandMeta, PluginDiagnostic, PluginMeta, PluginScope, PluginStatus,
    load_plugins_state, loader,
};

/// Result of scanning plugin directories and resolving active CLI commands.
#[derive(Debug, Default, Clone)]
pub struct PluginRegistry {
    plugins: Vec<DiscoveredPlugin>,
    active_commands: Vec<PluginCommandMeta>,
    warnings: Vec<String>,
}

impl PluginRegistry {
    /// Discover plugins from `TUNR_PLUGIN_PATH`, active workspace `<working-dir>/plugins`,
    /// and global `<config_root>/tunr/plugins`.
    ///
    /// Respects `TUNR_NO_PLUGINS=1|true|yes` as an escape hatch returning an empty registry.
    pub fn discover(paths: Option<&AppPaths>, builtin_names: &HashSet<String>) -> Self {
        let no_plugins = is_no_plugins_env_set(std::env::var_os("TUNR_NO_PLUGINS").as_deref());
        let env_dirs: Vec<PathBuf> = std::env::var_os("TUNR_PLUGIN_PATH")
            .map(|raw| {
                std::env::split_paths(&raw)
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let workspace_dir = paths.map(|p| p.plugins_dir.clone());
        let global_dir = paths::resolve_global_plugins_dir().ok();

        let mut warnings = Vec::new();
        let mut disabled = BTreeSet::new();
        if let Ok(global_state_path) = paths::resolve_global_plugins_config_path() {
            match load_plugins_state(&global_state_path) {
                Ok(state) => disabled.extend(state.disabled),
                Err(err) => warnings.push(format!(
                    "failed to load global plugin state {}: {err}",
                    global_state_path.display()
                )),
            }
        }
        if let Some(p) = paths {
            match load_plugins_state(&p.plugins_config_path) {
                Ok(state) => disabled.extend(state.disabled),
                Err(err) => warnings.push(format!(
                    "failed to load workspace plugin state {}: {err}",
                    p.plugins_config_path.display()
                )),
            }
        }

        let mut reg = Self::discover_with_dirs(
            env_dirs,
            workspace_dir,
            global_dir,
            disabled,
            builtin_names,
            no_plugins,
        );
        reg.warnings.splice(0..0, warnings);
        reg
    }

    /// Testable discovery core with explicit directories and disabled set.
    pub fn discover_with_dirs(
        env_dirs: Vec<PathBuf>,
        workspace_dir: Option<PathBuf>,
        global_dir: Option<PathBuf>,
        disabled: BTreeSet<String>,
        builtin_names: &HashSet<String>,
        no_plugins: bool,
    ) -> Self {
        if no_plugins {
            return Self::default();
        }

        let mut candidate_files: Vec<(PluginScope, PathBuf)> = Vec::new();
        let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
        let mut warnings = Vec::new();

        let mut push_dir = |scope: PluginScope, dir: PathBuf| {
            let key = crate::platform::canonicalize_clean(&dir).unwrap_or_else(|_| dir.clone());
            if !seen_dirs.insert(key) {
                return;
            }
            match list_shared_libraries_sorted(&dir, scope == PluginScope::Env) {
                Ok(files) => {
                    for file in files {
                        candidate_files.push((scope, file));
                    }
                }
                Err(msg) => warnings.push(msg),
            }
        };

        for dir in env_dirs {
            push_dir(PluginScope::Env, dir);
        }
        if let Some(dir) = workspace_dir {
            push_dir(PluginScope::Workspace, dir);
        }
        if let Some(dir) = global_dir {
            push_dir(PluginScope::Global, dir);
        }

        let inspected: Vec<(PluginScope, PathBuf, std::result::Result<PluginMeta, PluginDiagnostic>)> =
            candidate_files
                .into_iter()
                .map(|(scope, path)| {
                    let res = loader::inspect_plugin_library_detailed(&path);
                    (scope, path, res)
                })
                .collect();

        let mut reg = Self::from_inspected(inspected, &disabled, builtin_names);
        reg.warnings.extend(warnings);
        reg
    }

    /// Pure resolution step from inspected metadata (enables deterministic unit tests without `.so` files).
    pub(crate) fn from_inspected(
        inspected: Vec<(PluginScope, PathBuf, std::result::Result<PluginMeta, PluginDiagnostic>)>,
        disabled: &BTreeSet<String>,
        builtin_names: &HashSet<String>,
    ) -> Self {
        let mut plugins = Vec::with_capacity(inspected.len());
        let mut active_commands = Vec::new();
        let mut claimed_plugins: HashMap<String, PathBuf> = HashMap::new();
        let mut claimed_commands: HashMap<String, String> = HashMap::new();

        for (scope, path, res) in inspected {
            let meta = match res {
                Ok(m) => m,
                Err(diag) => {
                    plugins.push(DiscoveredPlugin {
                        path,
                        scope,
                        meta: None,
                        status: PluginStatus::LoadError(diag),
                        active_commands: Vec::new(),
                        warnings: Vec::new(),
                    });
                    continue;
                }
            };

            if let Some(existing_path) = claimed_plugins.get(&meta.name) {
                plugins.push(DiscoveredPlugin {
                    path,
                    scope,
                    status: PluginStatus::Shadowed {
                        by: existing_path.clone(),
                    },
                    meta: Some(meta),
                    active_commands: Vec::new(),
                    warnings: Vec::new(),
                });
                continue;
            }
            claimed_plugins.insert(meta.name.clone(), path.clone());

            if disabled.contains(&meta.name) {
                plugins.push(DiscoveredPlugin {
                    path,
                    scope,
                    status: PluginStatus::Disabled,
                    meta: Some(meta),
                    active_commands: Vec::new(),
                    warnings: Vec::new(),
                });
                continue;
            }

            let mut plugin_active_cmds = Vec::new();
            let mut warnings = Vec::new();

            for cmd in &meta.commands {
                if builtin_names.contains(&cmd.name) {
                    warnings.push(format!(
                        "command '{}' conflicts with a built-in command and was skipped",
                        cmd.name
                    ));
                    continue;
                }
                if let Some(owner) = claimed_commands.get(&cmd.name) {
                    warnings.push(format!(
                        "command '{}' conflicts with plugin '{}' and was skipped",
                        cmd.name, owner
                    ));
                    continue;
                }

                // Filter conflicting aliases individually without dropping the primary command.
                let mut valid_aliases = Vec::new();
                for alias in &cmd.aliases {
                    if alias == &cmd.name {
                        continue;
                    }
                    if builtin_names.contains(alias) {
                        warnings.push(format!(
                            "alias '{}' for '{}' conflicts with a built-in command and was skipped",
                            alias, cmd.name
                        ));
                    } else if let Some(owner) = claimed_commands.get(alias) {
                        warnings.push(format!(
                            "alias '{}' for '{}' conflicts with plugin '{}' and was skipped",
                            alias, cmd.name, owner
                        ));
                    } else {
                        claimed_commands.insert(alias.clone(), meta.name.clone());
                        valid_aliases.push(alias.clone());
                    }
                }

                claimed_commands.insert(cmd.name.clone(), meta.name.clone());
                let mut effective_cmd = cmd.clone();
                effective_cmd.aliases = valid_aliases;
                plugin_active_cmds.push(effective_cmd.name.clone());
                active_commands.push(effective_cmd);
            }

            plugins.push(DiscoveredPlugin {
                path,
                scope,
                meta: Some(meta),
                status: PluginStatus::Enabled,
                active_commands: plugin_active_cmds,
                warnings,
            });
        }

        Self {
            plugins,
            active_commands,
            warnings: Vec::new(),
        }
    }

    pub fn push_warning(&mut self, warning: impl Into<String>) {
        self.warnings.push(warning.into());
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn plugins(&self) -> &[DiscoveredPlugin] {
        &self.plugins
    }

    pub fn active_commands(&self) -> &[PluginCommandMeta] {
        &self.active_commands
    }

    pub fn find_plugin(&self, name: &str) -> Option<&DiscoveredPlugin> {
        self.plugins
            .iter()
            .find(|p| p.meta.as_ref().is_some_and(|m| m.name == name))
            .or_else(|| self.plugins.iter().find(|p| p.display_name() == name))
    }

    pub fn find_command(&self, plugin_name: &str, command_name: &str) -> Option<&PluginCommandMeta> {
        self.active_commands
            .iter()
            .find(|c| c.plugin_name == plugin_name && c.name == command_name)
    }

    /// If `token` matches a command name or alias belonging to a **disabled** plugin,
    /// return that plugin's name for actionable error messaging.
    pub fn find_disabled_command_owner(&self, token: &str) -> Option<&str> {
        for plugin in &self.plugins {
            if plugin.status != PluginStatus::Disabled {
                continue;
            }
            if let Some(meta) = &plugin.meta {
                for cmd in &meta.commands {
                    if cmd.name == token || cmd.aliases.iter().any(|a| a == token) {
                        return Some(meta.name.as_str());
                    }
                }
            }
        }
        None
    }

    /// Return the count of discovered plugins that failed to load.
    pub fn load_error_count(&self) -> usize {
        self.plugins
            .iter()
            .filter(|p| matches!(p.status, PluginStatus::LoadError(_)))
            .count()
    }
}

pub(crate) fn is_no_plugins_env_set(raw: Option<&OsStr>) -> bool {
    let Some(val) = raw.and_then(|v| v.to_str()) else {
        return false;
    };
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

fn list_shared_libraries_sorted(
    dir: &Path,
    warn_if_missing: bool,
) -> std::result::Result<Vec<PathBuf>, String> {
    if !dir.exists() {
        if warn_if_missing {
            return Err(format!(
                "TUNR_PLUGIN_PATH entry does not exist: {}",
                dir.display()
            ));
        }
        return Ok(Vec::new());
    }
    if !dir.is_dir() {
        return Err(format!(
            "plugin directory path is not a directory: {}",
            dir.display()
        ));
    }
    let entries = fs::read_dir(dir).map_err(|err| {
        format!(
            "failed to read plugin directory {}: {err}",
            dir.display()
        )
    })?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && is_shared_library_path(path))
        .collect();
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginErrorKind;

    fn sample_meta(plugin: &str, cmds: &[(&str, &[&str])]) -> PluginMeta {
        PluginMeta {
            abi_version: 1,
            name: plugin.to_string(),
            version: "0.1.0".to_string(),
            description: format!("{plugin} description"),
            author: None,
            commands: cmds
                .iter()
                .map(|(name, aliases)| PluginCommandMeta {
                    plugin_name: plugin.to_string(),
                    plugin_path: PathBuf::from(format!("/plugins/lib{plugin}.so")),
                    name: (*name).to_string(),
                    about: format!("Run {name}"),
                    long_about: None,
                    usage: None,
                    aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
                    args: Vec::new(),
                    pass_through_args: false,
                    custom_help: false,
                    requires_workspace: false,
                })
                .collect(),
        }
    }

    #[test]
    fn precedence_shadows_duplicate_plugins_and_protects_builtins() {
        let builtins: HashSet<String> = ["play", "plugin", "status", "help"]
            .into_iter()
            .map(String::from)
            .collect();

        let inspected = vec![
            (
                PluginScope::Workspace,
                PathBuf::from("/ws/plugins/libalpha.so"),
                Ok(sample_meta("alpha", &[("play", &[]), ("hello", &["hi", "status"])])),
            ),
            (
                PluginScope::Global,
                PathBuf::from("/global/plugins/libalpha.so"),
                Ok(sample_meta("alpha", &[("other", &[])])),
            ),
            (
                PluginScope::Global,
                PathBuf::from("/global/plugins/libbeta.so"),
                Ok(sample_meta("beta", &[("hello", &[]), ("world", &[])])),
            ),
            (
                PluginScope::Global,
                PathBuf::from("/global/plugins/libbroken.so"),
                Err(PluginDiagnostic::new(
                    PluginErrorKind::MissingEntrySymbol,
                    "bad symbol",
                )),
            ),
        ];

        let reg = PluginRegistry::from_inspected(inspected, &BTreeSet::new(), &builtins);
        assert_eq!(reg.plugins().len(), 4);

        // Workspace alpha wins; `play` command and `status` alias skipped due to built-ins.
        assert_eq!(reg.plugins()[0].status, PluginStatus::Enabled);
        assert_eq!(reg.plugins()[0].active_commands, vec!["hello"]);
        assert_eq!(reg.plugins()[0].warnings.len(), 2);

        // Global alpha shadowed by workspace alpha.
        assert!(matches!(reg.plugins()[1].status, PluginStatus::Shadowed { .. }));

        // Beta's `hello` conflicts with alpha's `hello`, but `world` succeeds.
        assert_eq!(reg.plugins()[2].active_commands, vec!["world"]);
        assert_eq!(reg.plugins()[2].warnings.len(), 1);

        // Broken plugin recorded cleanly as LoadError.
        assert!(matches!(reg.plugins()[3].status, PluginStatus::LoadError(_)));

        // Active commands list contains only `hello` (with alias `hi`) and `world`.
        assert_eq!(reg.active_commands().len(), 2);
        assert_eq!(reg.active_commands()[0].name, "hello");
        assert_eq!(reg.active_commands()[0].aliases, vec!["hi"]);
        assert_eq!(reg.active_commands()[1].name, "world");
    }

    #[test]
    fn disabled_plugins_do_not_register_commands() {
        let builtins = HashSet::new();
        let disabled: BTreeSet<String> = ["alpha".to_string()].into_iter().collect();
        let inspected = vec![(
            PluginScope::Workspace,
            PathBuf::from("/ws/plugins/libalpha.so"),
            Ok(sample_meta("alpha", &[("hello", &["hi"])])),
        )];

        let reg = PluginRegistry::from_inspected(inspected, &disabled, &builtins);
        assert_eq!(reg.plugins()[0].status, PluginStatus::Disabled);
        assert!(reg.active_commands().is_empty());
        assert_eq!(reg.find_disabled_command_owner("hello"), Some("alpha"));
        assert_eq!(reg.find_disabled_command_owner("hi"), Some("alpha"));
        assert_eq!(reg.find_disabled_command_owner("unknown"), None);
    }

    #[test]
    fn missing_env_plugin_dir_records_registry_warning() {
        let missing = std::env::temp_dir().join(format!(
            "tunr-missing-plugin-dir-{}",
            uuid::Uuid::new_v4()
        ));
        let reg = PluginRegistry::discover_with_dirs(
            vec![missing],
            None,
            None,
            BTreeSet::new(),
            &HashSet::new(),
            false,
        );
        assert_eq!(reg.warnings().len(), 1);
        assert!(reg.warnings()[0].contains("TUNR_PLUGIN_PATH"));
    }

    #[test]
    fn no_plugins_env_flag_detection() {
        assert!(!is_no_plugins_env_set(None));
        assert!(!is_no_plugins_env_set(Some(OsStr::new("0"))));
        assert!(!is_no_plugins_env_set(Some(OsStr::new("false"))));
        assert!(is_no_plugins_env_set(Some(OsStr::new("1"))));
        assert!(is_no_plugins_env_set(Some(OsStr::new("TRUE"))));
        assert!(is_no_plugins_env_set(Some(OsStr::new("yes"))));
    }
}

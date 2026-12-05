//! Implementation of `tunr plugin` lifecycle management commands (`list`, `install`, `remove`,
//! `enable`, `disable`, `info`, `path`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{Result, TunrError};
use crate::paths::{self, AppPaths};
use crate::platform::{is_shared_library_path, shared_library_extension};
use crate::plugin::registry::PluginRegistry;
use crate::plugin::{PluginStatus, loader, set_plugin_disabled_state};

/// Resolve the target plugins directory and state file (`plugins.json`) for workspace or global scope.
pub fn resolve_plugin_scope_targets(
    paths: Option<&AppPaths>,
    global: bool,
) -> Result<(PathBuf, PathBuf)> {
    if global || paths.is_none() {
        Ok((
            paths::resolve_global_plugins_dir()?,
            paths::resolve_global_plugins_config_path()?,
        ))
    } else {
        let p = paths.expect("checked above");
        Ok((p.plugins_dir.clone(), p.plugins_config_path.clone()))
    }
}

/// Format and write `tunr plugin list` output.
pub fn list_plugins<W: Write>(
    registry: &PluginRegistry,
    show_all: bool,
    out: &mut W,
) -> Result<()> {
    for warn in registry.warnings() {
        writeln!(out, "warning: {warn}")?;
    }

    let entries: Vec<_> = registry
        .plugins()
        .iter()
        .filter(|p| show_all || !matches!(p.status, PluginStatus::Shadowed { .. }))
        .collect();

    if entries.is_empty() {
        writeln!(out, "No plugins installed.")?;
        return Ok(());
    }

    writeln!(out, "Plugins ({}):", entries.len())?;
    for entry in entries {
        let name = entry.display_name();
        let version = entry
            .meta
            .as_ref()
            .map(|m| format!("v{}", m.version))
            .unwrap_or_else(|| "-".to_string());
        let cmds = if entry.active_commands.is_empty() {
            match &entry.status {
                PluginStatus::Disabled => "(disabled)".to_string(),
                PluginStatus::Shadowed { by } => format!("(shadowed by {})", by.display()),
                PluginStatus::LoadError(diag) => format!("(error: {})", diag.message),
                PluginStatus::Enabled => "(no active commands)".to_string(),
            }
        } else {
            entry.active_commands.join(", ")
        };

        writeln!(
            out,
            "  {} {} [{} | {}] — {}",
            name,
            version,
            entry.scope,
            entry.status.label(),
            cmds
        )?;
        if let PluginStatus::LoadError(diag) = &entry.status
            && let Some(hint) = &diag.hint
        {
            writeln!(out, "    hint: {hint}")?;
        }
        for warn in &entry.warnings {
            writeln!(out, "    warning: {warn}")?;
        }
    }
    Ok(())
}

/// Validate a compiled shared library and install it atomically into `target_dir`.
pub fn install_plugin<W: Write>(
    source: &Path,
    target_dir: &Path,
    force: bool,
    out: &mut W,
) -> Result<()> {
    if !source.exists() {
        return Err(TunrError::NotFound(format!(
            "plugin file does not exist: {}",
            source.display()
        )));
    }
    if !source.is_file() {
        return Err(TunrError::InvalidArg(format!(
            "plugin path is not a regular file: {}",
            source.display()
        )));
    }
    if !is_shared_library_path(source) {
        return Err(TunrError::InvalidArg(format!(
            "expected a `.{}` shared library file, got: {}",
            shared_library_extension(),
            source.display()
        )));
    }

    // Validate ABI and descriptor before copying into the plugins directory.
    let meta = loader::inspect_plugin_library(source)?;

    fs::create_dir_all(target_dir)?;
    let filename = source.file_name().ok_or_else(|| {
        TunrError::InvalidArg(format!("invalid plugin filename: {}", source.display()))
    })?;
    let dest = target_dir.join(filename);

    let same_file = dest.exists()
        && crate::platform::canonicalize_clean(source)
            .ok()
            .zip(crate::platform::canonicalize_clean(&dest).ok())
            .is_some_and(|(a, b)| a == b);

    if dest.exists() && !force && !same_file {
        return Err(TunrError::AlreadyExists(format!(
            "plugin file already exists at {} (pass `--force` to overwrite)",
            dest.display()
        )));
    }

    if !same_file {
        let tmp_name = format!(
            ".{}.tmp-{}",
            filename.to_string_lossy(),
            uuid::Uuid::new_v4()
        );
        let tmp_path = target_dir.join(tmp_name);
        fs::copy(source, &tmp_path)?;
        if let Err(err) = fs::rename(&tmp_path, &dest) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
    }

    let cmd_names: Vec<&str> = meta.commands.iter().map(|c| c.name.as_str()).collect();
    writeln!(
        out,
        "Installed plugin '{}' v{} to {}",
        meta.name,
        meta.version,
        dest.display()
    )?;
    if cmd_names.is_empty() {
        writeln!(out, "  Commands: (none)")?;
    } else {
        writeln!(out, "  Commands: {}", cmd_names.join(", "))?;
    }
    Ok(())
}

/// Remove an installed plugin library matching `name` (by plugin ID or filename/stem) from `target_dir`.
pub fn remove_plugin<W: Write>(
    name: &str,
    target_dir: &Path,
    state_path: &Path,
    out: &mut W,
) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(TunrError::InvalidArg(
            "plugin name cannot be empty".to_string(),
        ));
    }

    let mut matched: Option<(PathBuf, String)> = None;
    if let Ok(entries) = fs::read_dir(target_dir) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_file() && is_shared_library_path(p))
            .collect();
        files.sort();

        for file in files {
            let file_name_match = file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == trimmed)
                || file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s == trimmed);

            let inspected_name = loader::inspect_plugin_library(&file)
                .ok()
                .map(|m| m.name);

            if inspected_name.as_deref() == Some(trimmed) || file_name_match {
                let canonical_name = inspected_name.unwrap_or_else(|| trimmed.to_string());
                matched = Some((file, canonical_name));
                break;
            }
        }
    }

    let Some((file_path, plugin_id)) = matched else {
        return Err(TunrError::NotFound(format!(
            "plugin '{trimmed}' not found in {}",
            target_dir.display()
        )));
    };

    fs::remove_file(&file_path)?;
    if state_path.exists() {
        let _ = set_plugin_disabled_state(state_path, &plugin_id, false);
    }

    writeln!(
        out,
        "Removed plugin '{}' ({})",
        plugin_id,
        file_path.display()
    )?;
    Ok(())
}

/// Enable or disable a discovered plugin by name in `state_path`.
pub fn set_plugin_enabled<W: Write>(
    name: &str,
    enabled: bool,
    state_path: &Path,
    registry: &PluginRegistry,
    out: &mut W,
) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(TunrError::InvalidArg(
            "plugin name cannot be empty".to_string(),
        ));
    }
    let Some(plugin) = registry.find_plugin(trimmed) else {
        return Err(TunrError::NotFound(format!(
            "unknown plugin '{trimmed}' (run `tunr plugin list` to view discovered plugins)"
        )));
    };
    let canonical = plugin.display_name();
    set_plugin_disabled_state(state_path, &canonical, !enabled)?;
    if enabled {
        writeln!(out, "Enabled plugin '{canonical}'.")?;
    } else {
        writeln!(out, "Disabled plugin '{canonical}'.")?;
    }
    Ok(())
}

/// Print detailed metadata, commands, arguments, and warnings for a single plugin.
pub fn show_plugin_info<W: Write>(
    name: &str,
    registry: &PluginRegistry,
    out: &mut W,
) -> Result<()> {
    let trimmed = name.trim();
    let Some(plugin) = registry.find_plugin(trimmed) else {
        return Err(TunrError::NotFound(format!(
            "unknown plugin '{trimmed}' (run `tunr plugin list` to view discovered plugins)"
        )));
    };

    writeln!(out, "Plugin: {}", plugin.display_name())?;
    writeln!(out, "Path:   {}", plugin.path.display())?;
    writeln!(out, "Scope:  {}", plugin.scope)?;
    writeln!(out, "Status: {}", plugin.status.label())?;

    match &plugin.status {
        PluginStatus::Shadowed { by } => {
            writeln!(out, "Shadowed by: {}", by.display())?;
        }
        PluginStatus::LoadError(diag) => {
            writeln!(out, "Error:  {}", diag.message)?;
            if let Some(hint) = &diag.hint {
                writeln!(out, "Hint:   {hint}")?;
            }
        }
        _ => {}
    }

    if let Some(meta) = &plugin.meta {
        writeln!(out, "Version: {}", meta.version)?;
        writeln!(out, "ABI:     v{}", meta.abi_version)?;
        if let Some(author) = &meta.author {
            writeln!(out, "Author:  {author}")?;
        }
        writeln!(out, "About:   {}", meta.description)?;
        writeln!(out, "Commands ({}):", meta.commands.len())?;
        for cmd in &meta.commands {
            let active = plugin.active_commands.iter().any(|c| c == &cmd.name);
            let active_label = if active { "active" } else { "inactive" };
            let aliases = if cmd.aliases.is_empty() {
                String::new()
            } else {
                format!(" (aliases: {})", cmd.aliases.join(", "))
            };
            writeln!(
                out,
                "  - {}{} [{}] — {}",
                cmd.name, aliases, active_label, cmd.about
            )?;
        }
    }

    for warn in &plugin.warnings {
        writeln!(out, "Warning: {warn}")?;
    }
    Ok(())
}

/// Ensure `target_dir` exists and print its path.
pub fn print_plugins_path<W: Write>(target_dir: &Path, out: &mut W) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    writeln!(out, "{}", target_dir.display())?;
    Ok(())
}

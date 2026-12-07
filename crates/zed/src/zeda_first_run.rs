//! Zeda keeps its own config and data directories (see `paths::APP_NAME`), so
//! it can run next to a stock Zed install without the two interfering. On the
//! first launch it copies the user's Zed configuration once, so the fork starts
//! with familiar settings. Afterwards the two configurations are independent.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Configuration files and directories copied from Zed. Chat history and
/// caches are left behind on purpose.
const IMPORTED_CONFIG_ENTRIES: &[&str] = &[
    "settings.json",
    "keymap.json",
    "tasks.json",
    "debug.json",
    "snippets",
    "themes",
    "prompts",
];

/// The stock Zed config directory that sits next to Zeda's.
fn zed_config_dir(zeda_config_dir: &Path) -> Option<PathBuf> {
    let parent = zeda_config_dir.parent()?;
    let name = if cfg!(target_os = "windows") {
        "Zed"
    } else {
        "zed"
    };
    let dir = parent.join(name);
    (dir != zeda_config_dir).then_some(dir)
}

/// Copies Zed's configuration into Zeda's config directory if Zeda has no
/// settings yet. Other files may already be there (e.g. a prompt library
/// created before the first real launch), so a missing settings file, not a
/// missing directory, marks the first run. Existing files are never replaced.
pub fn import_zed_config_on_first_run(zeda_config_dir: &Path) {
    if zeda_config_dir.join("settings.json").exists() {
        return;
    }
    let Some(zed_config_dir) = zed_config_dir(zeda_config_dir) else {
        return;
    };
    if !zed_config_dir.is_dir() {
        return;
    }
    if let Err(error) = import_config(&zed_config_dir, zeda_config_dir) {
        eprintln!(
            "failed to import Zed configuration from {}: {error}",
            zed_config_dir.display()
        );
    }
}

fn import_config(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in IMPORTED_CONFIG_ENTRIES {
        let source = from.join(entry);
        let target = to.join(entry);
        if source.is_dir() {
            copy_dir(&source, &target)?;
        } else if source.is_file() && !target.exists() {
            fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = to.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if file_type.is_file() && !target.exists() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_imports_zed_config_once() {
        let root = tempfile::tempdir().unwrap();
        let zed = root.path().join("zed");
        let zeda = root.path().join("zeda");
        fs::create_dir_all(zed.join("themes")).unwrap();
        fs::write(zed.join("settings.json"), "{\"vim_mode\": true}").unwrap();
        fs::write(zed.join("themes/my.json"), "{}").unwrap();
        fs::write(zed.join("settings_backup.json"), "{}").unwrap();
        // Something created Zeda's config directory before the first launch.
        fs::create_dir_all(zeda.join("prompts")).unwrap();

        import_zed_config_on_first_run(&zeda);
        assert_eq!(
            fs::read_to_string(zeda.join("settings.json")).unwrap(),
            "{\"vim_mode\": true}"
        );
        assert!(zeda.join("themes/my.json").is_file());
        assert!(!zeda.join("settings_backup.json").exists());

        // Later changes in Zed don't leak into an existing Zeda config.
        fs::write(zed.join("settings.json"), "{}").unwrap();
        import_zed_config_on_first_run(&zeda);
        assert_eq!(
            fs::read_to_string(zeda.join("settings.json")).unwrap(),
            "{\"vim_mode\": true}"
        );
    }
}

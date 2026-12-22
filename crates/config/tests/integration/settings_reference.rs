//! The committed settings reference matches the settings registry.

use std::ffi::OsStr;
use std::path::Path;

use hearthsound_config::SettingsRegistry;
use hearthsound_config::reference::settings_reference;

/// The environment variable that makes the test rewrite the reference.
const UPDATE_VAR: &str = "HEARTHSOUND_UPDATE_SETTINGS_REFERENCE";

#[test]
fn the_committed_reference_is_current() -> Result<(), Box<dyn std::error::Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("settings-reference.md");
    let rendered = settings_reference(&SettingsRegistry::builtin());

    if std::env::var_os(UPDATE_VAR).as_deref() == Some(OsStr::new("1")) {
        std::fs::write(&path, &rendered)?;
        return Ok(());
    }

    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == rendered,
        "{} does not match the settings registry; run `cargo xtask settings-doc`",
        path.display()
    );
    Ok(())
}

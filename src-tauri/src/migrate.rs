/// One-time migration from the old Electron AntiSnipe app.
///
/// The old Electron app stored user data in:
///   %APPDATA%\AntiSnipe\               (or \antisnipe\ — try both)
///     destinations.json — identical schema to our file
///
/// This module runs once on first launch of the new Tauri build, copies
/// the destinations it finds, and writes a `.migrated_v1` sentinel so it never runs again.

use std::path::{Path, PathBuf};

// ──────────────────────────────────────────────────────────────────────────────

pub struct MigrationResult {
    pub destinations_count: usize,
}

/// Run migration.  Returns `Some(result)` on first run (even if nothing was
/// found), `None` if the sentinel already exists (already migrated).
pub fn run(new_data_dir: &Path) -> Option<MigrationResult> {
    // Never run twice
    let sentinel = new_data_dir.join(".migrated_v1");
    if sentinel.exists() {
        return None;
    }

    let mut result = MigrationResult {
        destinations_count: 0,
    };

    if let Some(old_dir) = find_old_data_dir() {
        migrate_destinations(&old_dir, new_data_dir, &mut result);
    }

    // Write sentinel regardless — even "nothing found" counts as done so we
    // don't scan the filesystem on every subsequent launch.
    let _ = std::fs::write(&sentinel, "1");

    Some(result)
}

// ── Destinations ──────────────────────────────────────────────────────────────

fn migrate_destinations(old_dir: &Path, new_dir: &Path, result: &mut MigrationResult) {
    let old_file = old_dir.join("destinations.json");
    let new_file = new_dir.join("destinations.json");

    if !old_file.exists() || new_file.exists() {
        return;
    }

    if let Ok(data) = std::fs::read_to_string(&old_file) {
        // Validate it's a JSON array
        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(&data) {
            let count = arr.len();
            if std::fs::write(&new_file, data).is_ok() {
                result.destinations_count = count;
            }
        }
    }
}

// ── Path detection ────────────────────────────────────────────────────────────

/// Find the old Electron app's userData directory.
/// Electron uses `productName` for the folder, which is "AntiSnipe".
fn find_old_data_dir() -> Option<PathBuf> {
    let appdata = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .ok()?;
    let base = PathBuf::from(appdata);

    // Try both casings — Electron uses productName ("AntiSnipe") but some
    // older builds or manual installs might have lowercase.
    for name in &["AntiSnipe", "antisnipe", "Antisnipe"] {
        let candidate = base.join(name);
        if candidate.is_dir()
            && candidate.join("destinations.json").exists()
        {
            return Some(candidate);
        }
    }
    None
}

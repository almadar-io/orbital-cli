//! A command that runs as an installed program refuses language data this orb cannot read with the typed error,
//! never a panic (G-CROSS-765).

use orbital_core::json_value::from_json_str;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub(super) fn project(unreadable_access: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("package.json"), r#"{"name":"preflight-test","private":true}"#).unwrap();
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    let start = Path::new(env!("CARGO_MANIFEST_DIR"));
    orbital_test_support::link_installed_language(dir.path(), start);
    let std = dir.path().join("node_modules/@almadar/std");
    let manifest_path = std.join("package.json");
    let mut manifest: serde_json::Value = from_json_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["orb"] = serde_json::json!({ "prefix": "almadar-std", "source": "behaviors/lolo", "language": ">=0.0.0" });
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    orbital_test_support::link_installed_std_programs(&std, start);
    if unreadable_access {
        let ops_path = std.join("canonical-operators.json");
        let mut ops: serde_json::Value = from_json_str(&std::fs::read_to_string(&ops_path).unwrap()).unwrap();
        ops["operators"]["kernel/commit"]["grant"][0]["access"] = serde_json::json!("an-access-this-orb-cannot-read");
        std::fs::write(&ops_path, ops.to_string()).unwrap();
    }
    std::fs::write(dir.path().join("a.lolo"), "orbital A {\n  entity A [runtime] {\n    n : number = 0\n  }\n}\n").unwrap();
    dir
}

pub(super) fn orb(dir: &Path, args: &[&str]) -> Output {
    Command::new(PathBuf::from(env!("CARGO_BIN_EXE_orb")))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("ALMADAR_DERIVED_CACHE", dir.join(".derived"))
        .output()
        .expect("run orb")
}

#[test]
fn a_command_program_refuses_an_operator_table_it_cannot_read_with_the_typed_error() {
    let dir = project(true);
    let out = orb(dir.path(), &["validate", "a.lolo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "orb validate ran on unreadable language data: {stderr}");
    assert!(!stderr.contains("panicked"), "orb panicked instead of refusing: {stderr}");
    assert!(stderr.contains("ORB_LANGUAGE_DATA_INCOMPATIBLE"), "no typed refusal: {stderr}");
}

#[test]
fn control_a_command_program_on_readable_language_data_is_not_refused_by_the_preflight() {
    let dir = project(false);
    let out = orb(dir.path(), &["validate", "a.lolo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("ORB_LANGUAGE_DATA_"), "readable language data refused: {stderr}");
    assert!(!stderr.contains("panicked"), "orb panicked: {stderr}");
}

#[test]
fn ir_version_prints_the_ir_this_orb_emits_even_where_the_language_data_cannot_be_read() {
    let dir = project(true);
    let out = orb(dir.path(), &["--ir-version"]);
    assert!(out.status.success(), "orb --ir-version failed: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{}\n", orbital_core::shell_protocol::IR_VERSION));
}

#[test]
fn control_the_version_line_keeps_its_shape_so_an_older_std_still_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let out = orb(dir.path(), &["--version"]);
    let line = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        line,
        format!("orb {} (language {})\n", env!("CARGO_PKG_VERSION"), orbital_core::language_data::LANGUAGE_READS),
        "std-orb-packages, std-orb-language and std-orb-mcp parse this line strictly"
    );
}

/// `project(false)` with its `@almadar/core` link replaced by a directory whose entries link the installed core's,
/// except a package.json whose `orbLanguage.version` is `language`.
fn project_with_core_language(language: &str) -> tempfile::TempDir {
    let dir = project(false);
    let link = dir.path().join("node_modules/@almadar/core");
    let installed = std::fs::read_link(&link).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::fs::create_dir_all(&link).unwrap();
    for entry in std::fs::read_dir(&installed).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "package.json" {
            std::os::unix::fs::symlink(entry.path(), link.join(entry.file_name())).unwrap();
        }
    }
    let mut manifest: serde_json::Value =
        from_json_str(&std::fs::read_to_string(installed.join("package.json")).unwrap()).unwrap();
    manifest["orbLanguage"]["version"] = serde_json::json!(language);
    std::fs::write(link.join("package.json"), manifest.to_string()).unwrap();
    dir
}

fn next_minor(language: &str) -> String {
    let parts: Vec<u64> = language.split('.').map(|p| p.parse().unwrap()).collect();
    format!("{}.{}.0", parts[0], parts[1] + 1)
}

#[test]
fn an_orb_reading_a_core_language_newer_than_its_build_names_both_versions() {
    let newer = next_minor(orbital_lolo::lower::LANGUAGE_BUILT);
    let dir = project_with_core_language(&newer);
    let out = orb(dir.path(), &["lower", "a.lolo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "orb lowered against a newer language: {stderr}");
    assert!(!stderr.contains("panicked"), "orb panicked instead of refusing: {stderr}");
    assert!(
        stderr.contains(&newer) && stderr.contains(orbital_lolo::lower::LANGUAGE_BUILT),
        "the refusal does not name both languages: {stderr}"
    );
}

#[test]
fn control_an_orb_reading_the_language_it_was_built_against_lowers() {
    let dir = project_with_core_language(orbital_lolo::lower::LANGUAGE_BUILT);
    let out = orb(dir.path(), &["lower", "a.lolo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("ORB_LANGUAGE_DATA_"), "the built language was refused: {stderr}");
    assert!(!stderr.contains("panicked"), "orb panicked: {stderr}");
}

#[test]
fn language_data_packs_and_bundle_print_the_installed_language_as_json() {
    let dir = project(false);
    let packs = orb(dir.path(), &["language-data", "packs"]);
    assert!(packs.status.success(), "language-data packs failed: {}", String::from_utf8_lossy(&packs.stderr));
    let packs: serde_json::Value = from_json_str(&String::from_utf8_lossy(&packs.stdout)).unwrap();
    for pack in packs.as_array().expect("packs is an array") {
        for field in ["package", "version", "language", "vocabulary"] {
            assert!(pack.get(field).is_some(), "a pack lacks `{field}`: {pack}");
        }
    }
    let bundle = orb(dir.path(), &["language-data", "bundle"]);
    assert!(bundle.status.success(), "language-data bundle failed: {}", String::from_utf8_lossy(&bundle.stderr));
    let bundle: serde_json::Value = from_json_str(&String::from_utf8_lossy(&bundle.stdout)).unwrap();
    assert_eq!(bundle["vocabularies"], packs, "the bundle carries the same packs");
    assert!(bundle["core"]["patterns"].is_object() || bundle["core"]["patterns"].is_array());
    assert!(bundle["std"]["operators"].is_object());
}

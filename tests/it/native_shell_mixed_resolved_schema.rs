//! `orb compile --frontend ios|android` (the mixed path) bundles the same
//! resolved `program.orb` the `--shell` path does — without it the in-app
//! kernel has nothing to mount. Uses `01-basic-entity.orb`, which has no
//! `uses` peers, so it runs in a standalone checkout. Nothing is linked, so
//! each compile gets a stub native-gpu bundle through `ORBITAL_NATIVE_GPU_LIB_DIR`.

use crate::common;

use orbital_core::native_bundle::{file_sha256, NativeBundleManifest};
use orbital_core::schema::{parse_schema, TraitReference};
use orbital_core::shell_protocol::describe;
use std::path::{Path, PathBuf};
use std::process::Command;

const IOS_PROGRAM: &str = "frontend/program.orb";
const ANDROID_PROGRAM: &str = "frontend/app/src/main/assets/program.orb";

fn orbital_rust_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// A bundle the shell's verification accepts: headers of the right kind, matching hashes.
fn stub_bundle(frontend: &str, dir: &Path) {
    let (library, feature_set, targets, header): (&str, &str, &[&str], Vec<u8>) = match frontend {
        "ios" => (
            "liborbital_shell_ios_native_host.a",
            "native-audio",
            &["aarch64-apple-ios", "aarch64-apple-ios-sim"],
            b"!<arch>\nstub".to_vec(),
        ),
        "android" => {
            let mut elf = vec![0u8; 64];
            elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
            elf[18..20].copy_from_slice(&183u16.to_le_bytes());
            (
                "liborbital_android_native_gpu.so",
                "native-a11y,native-audio",
                &["arm64-v8a"],
                elf,
            )
        }
        other => panic!("no native bundle for {other}"),
    };
    let shell = common::orbital().with_file_name(format!(
        "orb-shell-{frontend}{}",
        std::env::consts::EXE_SUFFIX
    ));
    let shell_version = describe(&shell).expect("shell describe").version;
    let libraries = targets
        .iter()
        .map(|target| {
            let path = dir.join(target).join(library);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &header).unwrap();
            (target.to_string(), file_sha256(&path).unwrap())
        })
        .collect();
    let manifest = NativeBundleManifest {
        contract_version: 1,
        shell_version,
        feature_set: feature_set.to_string(),
        libraries,
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

fn compile_frontend(frontend: &str, tag: &str) -> PathBuf {
    let out_dir = std::env::temp_dir().join(format!(
        "mixed-resolved-schema-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&out_dir);
    let mut command = Command::new(common::orbital());
    command
        .args([
            "compile",
            orbital_rust_root()
                .join("test-schemas/01-basic-entity.orb")
                .to_str()
                .unwrap(),
            "--frontend",
            frontend,
            "-o",
            out_dir.to_str().unwrap(),
        ])
        .current_dir(orbital_rust_root());
    let bundle = out_dir.with_extension("native-gpu");
    if frontend != "typescript" {
        stub_bundle(frontend, &bundle);
        command
            .env("ORBITAL_NATIVE_GPU_LIB_DIR", &bundle)
            .env_remove("ORBITAL_NATIVE_GPU_RESEARCH");
    }
    let output = command.output().expect("spawn orbital");
    let _ = std::fs::remove_dir_all(&bundle);
    assert!(
        output.status.success(),
        "compile --frontend {frontend} failed.\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    out_dir
}

fn assert_resolved_program(resource: &Path) {
    assert!(
        resource.is_file(),
        "expected program.orb at {}",
        resource.display()
    );
    let schema = parse_schema(&std::fs::read_to_string(resource).unwrap())
        .expect("valid OrbitalSchema");
    let traits: Vec<_> = schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .collect();
    assert!(!traits.is_empty());
    assert!(
        traits
            .iter()
            .all(|t| matches!(t, TraitReference::Inline(_))),
        "schema not fully resolved"
    );
}

#[test]
fn frontend_ios_output_contains_resolved_schema_json() {
    let out = compile_frontend("ios", "ios");
    assert_resolved_program(&out.join(IOS_PROGRAM));
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn frontend_android_output_contains_resolved_schema_json() {
    let out = compile_frontend("android", "android");
    assert_resolved_program(&out.join(ANDROID_PROGRAM));
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn control_frontend_typescript_output_carries_no_native_resolved_schema() {
    let out = compile_frontend("typescript", "ts");
    assert!(!out.join(IOS_PROGRAM).exists());
    assert!(!out.join(ANDROID_PROGRAM).exists());
    let _ = std::fs::remove_dir_all(&out);
}

//! A server hand-off carrying `orb-log-levels` (the program's declared `logLevels`) sets those
//! levels before the served kernel boots, under the environment.

use crate::language_data_preflight::{orb, project};
use orbital_core::json_value::from_json_str;
use std::path::{Path, PathBuf};
use std::process::Command;

const SERVED: &str = r#"app served [version: "1.0.0"]

orbital ServedOrbital {
  entity ServedRun [runtime] {
    id : string!
  }

  trait Served -> ServedRun {
    initial: ready

    state ready {
      INIT -> ready
        (log "served-debug-line" debug)
        (log "served-warn-line" warn)
    }
  }

  page boot as ServedStart -> Served
}
"#;

const SERVING_COMMAND: &str = r#"app fake-serve [
  version: "1.0.0",
  inbound: ["cli-fakeserve"],
  description: "Hands the program it is given back to the bootloader to serve."
]

orbital FakeServeOrbital {
  type FakeArgs = { argv : [string]!, cwd : string! }

  entity FakeRun [runtime] {
    id : string!
  }

  trait FakeServe -> FakeRun {
    initial: ready

    state ready {
      INIT -> ready
      FAKESERVE_CALLED -> ready
        (emit FAKESERVE_ANSWERED { status: 200, body: (default (array/first (object/get (json/parse @payload.rawBody FakeArgs) "argv")) ""), headers: __HEADERS__ })
    }

    listens {
      FAKESERVE_CALLED -> inbound "cli-fakeserve" answers FAKESERVE_ANSWERED {
        headers : Map string string
        rawBody : string
      }
    }

    emits {
      FAKESERVE_ANSWERED -> internal { status : number! body : string! headers : Map string string }
    }
  }

  page boot as FakeServeStart -> FakeServe
}
"#;

/// Serve `SERVED` through a command program whose hand-off declares `levels`, and answer orb's stderr.
fn serve(levels: Option<&str>, env_levels: Option<&str>) -> (bool, String) {
    let dir = project(false);
    let served = dir.path().join("served.lolo");
    std::fs::write(&served, SERVED).unwrap();
    let lowered = orb(dir.path(), &["lower", "served.lolo"]);
    let line: serde_json::Value = from_json_str(&String::from_utf8_lossy(&lowered.stdout)).unwrap();
    let body = line["orb"].to_string();

    let levels = levels.map(|l| format!(r#", "orb-log-levels": "{l}""#)).unwrap_or_default();
    let headers = format!(r#"{{ "orb-run": "server", "orb-app": "{}"{levels} }}"#, served.display());
    command_package(dir.path(), &SERVING_COMMAND.replace("__HEADERS__", &headers));

    let mut command = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_orb")));
    command
        .args(["fakeserve", body.as_str()])
        .current_dir(dir.path())
        .env("HOME", dir.path().join("home"))
        .env("ALMADAR_DERIVED_CACHE", dir.path().join(".derived"))
        .env_remove("LOG_LEVEL")
        .env_remove("ALMADAR_DEBUG")
        .env_remove("ALMADAR_LOG_LEVELS");
    if let Some(env_levels) = env_levels {
        command.env("ALMADAR_LOG_LEVELS", env_levels);
    }
    let out = command.output().expect("run orb");
    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn command_package(project: &Path, source: &str) {
    let package = project.join("node_modules/@fake/cli");
    let atoms = package.join("behaviors/lolo/cli/atoms");
    std::fs::create_dir_all(&atoms).unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{ "name": "@fake/cli", "version": "1.0.0", "orb": { "prefix": "fake", "source": "behaviors/lolo", "language": "*" } }"#,
    )
    .unwrap();
    std::fs::write(atoms.join("fake-serve.lolo"), source).unwrap();
}

#[test]
fn a_hand_off_declaring_log_levels_serves_with_them() {
    let (ok, stderr) = serve(Some("almadar:program=debug"), None);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("served-warn-line"), "the program never ran: {stderr}");
    assert!(stderr.contains("served-debug-line"), "the declared level was not applied: {stderr}");
}

#[test]
fn control_a_hand_off_declaring_no_log_levels_keeps_the_default_floor() {
    let (ok, stderr) = serve(None, None);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("served-warn-line"), "the program never ran: {stderr}");
    assert!(!stderr.contains("served-debug-line"), "debug fired undeclared: {stderr}");
}

#[test]
fn the_environment_overrides_the_declared_log_levels() {
    let (ok, stderr) = serve(Some("almadar:program=debug"), Some("almadar:program=warn"));
    assert!(ok, "{stderr}");
    assert!(stderr.contains("served-warn-line"), "the program never ran: {stderr}");
    assert!(!stderr.contains("served-debug-line"), "the declared level beat the environment: {stderr}");
}

#[test]
fn a_hand_off_declaring_an_unreadable_level_is_refused() {
    let (ok, stderr) = serve(Some("almadar:program=loud"), None);
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("orb-log-levels"), "{stderr}");
}

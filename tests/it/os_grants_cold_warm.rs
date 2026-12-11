//! G-CROSS-1131: `orb lint os-grants` answers the same on the first run over a program (nothing stored) and on the run that
//! reads it back from the derived cache: a grant no call uses is unused on both, and one used only behind a knob-gated
//! guard (and the chain it starts) is used on both (G-CROSS-1128).

use std::process::Command;

const PROGRAM: &str = r##"app dead-guard [
  version: "1.0.0",
  env: ["DG_FIRST", "DG_SECOND", "DG_THIRD"]
]

orbital DeadGuardOrbital {
  entity DeadGuardRow [runtime] {
    id : string!
    seen : string = ""
  }

  trait DeadGuard -> DeadGuardRow [server] {
    initial: idle

    state idle {
      INIT -> idle when @config.fromEnv
        (os/getenv "DG_FIRST" { emit: { success: DG_GOT, failure: DG_FAILED } })
      INIT -> idle when (not @config.fromEnv)
      DG_GOT -> idle
        (os/getenv "DG_SECOND" { emit: { success: DG_DONE, failure: DG_FAILED } })
      DG_DONE -> idle
        (set @entity.seen "done")
      DG_FAILED -> idle
    }

    emits {
      DG_GOT { value : { value : string }! }
      DG_DONE { value : { value : string }! }
      DG_FAILED { error : string }
    }

    listens {
      DG_GOT { value : { value : string }! }
      DG_DONE { value : { value : string }! }
      DG_FAILED { error : string }
    }

    config {
      fromEnv : boolean = false
    }
  }
}
"##;

fn lint(program: &std::path::Path, derived: &std::path::Path) -> (i32, String) {
    let out = Command::new(super::common::orb())
        .args(["lint", "os-grants"])
        .arg(program)
        .env("ALMADAR_DERIVED_CACHE", derived)
        .output()
        .expect("orb runs");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn a_first_lint_run_and_a_cached_one_report_the_same_unused_grant() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let derived = tempfile::TempDir::new().expect("derived dir");
    let program = dir.path().join("dead-guard.lolo");
    std::fs::write(&program, PROGRAM).expect("writes the program");
    let first = lint(&program, derived.path());
    let second = lint(&program, derived.path());
    for (name, (code, text)) in [("first", &first), ("second", &second)] {
        assert!(text.contains("ORB_OS_GRANT_UNUSED") && text.contains("DG_THIRD"), "the {name} run must report DG_THIRD unused (rc {code}): {text}");
        assert!(!text.contains("DG_FIRST") && !text.contains("DG_SECOND"), "the {name} run keeps the knob-gated grants used (rc {code}): {text}");
    }
    assert_eq!(first.1, second.1, "the cached run answers as the first");
}

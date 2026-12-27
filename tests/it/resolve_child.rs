//! `orb __resolve` (P-049): the child a serving orb resolves a program in. It stores the resolved program in the derived
//! disk cache before it exits and answers `{ stored }`, or `{ error }` for a program it cannot resolve.

use std::path::PathBuf;
use std::process::Command;

const PROGRAM: &str = r#"{
  "name": "note",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Note",
      "entity": { "name": "NoteState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "name": "NoteView",
          "linkedEntity": "NoteState",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "A note" }] ] }
            ]
          }
        }
      ],
      "pages": [ { "name": "NotePage", "path": "/", "traits": [ { "ref": "NoteView" } ] } ]
    }
  ]
}"#;

fn resolve_child(program: &std::path::Path, derived: &std::path::Path) -> serde_json::Value {
    resolve_child_for(program, derived, None)
}

fn resolve_child_for(program: &std::path::Path, derived: &std::path::Path, toolchain: Option<&str>) -> serde_json::Value {
    let orb = std::env::var("P086_R_ORB").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_orb")));
    let mut command = Command::new(orb);
    if let Ok(frozen) = std::env::var("P086_R_ROOT") {
        command.current_dir(&frozen).env("ALMADAR_ROOT", &frozen);
    }
    command.arg("__resolve").arg(program);
    if let Some(toolchain) = toolchain {
        command.arg("--toolchain").arg(toolchain);
    }
    let out = command
        .env("ALMADAR_DERIVED_CACHE", derived)
        .env("ORB_HANDED_OFF", "1")
        .output()
        .expect("orb runs");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("a JSON answer ({e}): {}", String::from_utf8_lossy(&out.stdout)))
}

fn stored_programs(derived: &std::path::Path) -> usize {
    walk(derived).into_iter().filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("program-"))).count()
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path()] })
        .collect()
}

#[test]
fn a_resolve_child_stores_the_program_before_it_answers() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let program = dir.path().join("note.orb");
    std::fs::write(&program, PROGRAM).expect("writes the program");
    let derived = dir.path().join("derived");
    assert_eq!(resolve_child(&program, &derived), serde_json::json!({ "stored": true }));
    assert_eq!(stored_programs(&derived), 1, "the resolved program is on disk when the child has answered");
}

#[test]
fn control_a_program_the_child_cannot_read_is_an_error_and_nothing_is_stored() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let derived = dir.path().join("derived");
    let answer = resolve_child(&dir.path().join("missing.orb"), &derived);
    assert!(answer.get("error").and_then(serde_json::Value::as_str).is_some_and(|e| e.contains("missing.orb")), "{answer}");
    assert_eq!(stored_programs(&derived), 0);
}

#[test]
fn a_child_given_another_toolchain_refuses_stores_nothing_and_deletes_nothing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let program = dir.path().join("note.orb");
    std::fs::write(&program, PROGRAM).expect("writes the program");
    let derived = dir.path().join("derived");
    let sibling = derived.join("lazy").join("parentfolder");
    std::fs::create_dir_all(&sibling).expect("sibling folder");
    std::fs::write(sibling.join("binary"), env!("CARGO_BIN_EXE_orb")).expect("binary mark");
    let answer = resolve_child_for(&program, &derived, Some("0000000000000000"));
    assert_eq!(answer["toolchainMismatch"]["parent"], "0000000000000000", "{answer}");
    assert!(answer.get("stored").is_none(), "{answer}");
    assert_eq!(stored_programs(&derived), 0);
    assert!(sibling.join("binary").exists(), "the refusing child deleted the parent's folder");
}

#[test]
fn control_a_child_given_its_own_toolchain_stores() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let program = dir.path().join("note.orb");
    std::fs::write(&program, PROGRAM).expect("writes the program");
    let derived = dir.path().join("derived");
    let mismatch = resolve_child_for(&program, &derived, Some("0000000000000000"));
    let child = mismatch["toolchainMismatch"]["child"].as_str().expect("the child names its key").to_string();
    assert_eq!(resolve_child_for(&program, &derived, Some(&child)), serde_json::json!({ "stored": true }));
    assert_eq!(stored_programs(&derived), 1);
}

const REFERENCE_APPS: [(&str, &str); 4] = [
    ("friday", "packages/almadar-behaviors/behaviors/lolo/project-friday/organisms/project-friday.lolo"),
    ("accounting", "packages/almadar-behaviors/behaviors/lolo/app/organisms/std-accounting-rasm.lolo"),
    ("trait-wars", "packages/almadar-behaviors/behaviors/lolo/trait-wars/organisms/trait-wars.lolo"),
    ("kflow", "packages/almadar-behaviors/behaviors/lolo/kflow/organisms/std-kflow.lolo"),
];

/// The tree the tools resolve: `P086_R_ROOT`, a frozen copy of the packages so peers' edits never move a digest, else `ALMADAR_ROOT`.
fn almadar_root() -> PathBuf {
    PathBuf::from(std::env::var("P086_R_ROOT").or_else(|_| std::env::var("ALMADAR_ROOT")).expect("P086_R_ROOT or ALMADAR_ROOT names the tree"))
}

fn resolve_wall(program: &std::path::Path) -> (std::time::Duration, String) {
    use sha2::{Digest, Sha256};
    let derived = tempfile::TempDir::new().expect("temp dir");
    let started = std::time::Instant::now();
    let answer = resolve_child(program, derived.path());
    let wall = started.elapsed();
    assert_eq!(answer, serde_json::json!({ "stored": true }), "{}", program.display());
    let hex = |bytes: &[u8]| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let linked = std::env::var_os("P086_R_LINK").is_some();
    let mut digests: Vec<String> = walk(derived.path())
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| {
            let program = p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("program-"));
            if !program && !linked {
                return None;
            }
            let stored = orbital_core::blobs::blob_json(&std::fs::read(&p).expect("reads the stored file")).expect("a stored file reads back with its `$def` references expanded");
            Some(match (program, linked) {
                (true, false) => hex(&serde_json::to_vec(&serde_json::json!([stored["schema"], stored["lazy"]])).expect("serializes")),
                (true, true) => linked_program(stored, &hex),
                (false, _) => linked_part(stored, &hex),
            })
        })
        .collect();
    digests.sort();
    (wall, digests.join("+"))
}

/// A stored lazy entry without its storage key: the key hashes the stored form, which sharing changes by design.
fn unkeyed(lazy: &serde_json::Value) -> serde_json::Value {
    serde_json::Value::Array(
        lazy.as_array()
            .into_iter()
            .flatten()
            .map(|entry| serde_json::json!({ "orbital": entry["orbital"], "orb_ref": entry["orb_ref"], "lazy": unkeyed(&entry["lazy"]) }))
            .collect(),
    )
}

/// The digest of a stored program with every bound use linked: content, whatever form its uses are stored in.
fn linked_program(mut stored: serde_json::Value, hex: &dyn Fn(&[u8]) -> String) -> String {
    let mut schema: orbital_core::OrbitalSchema = serde_json::from_value(stored["schema"].take()).expect("a stored schema reads typed");
    orbital_core_eval::link::link(&mut schema).expect("a stored program links");
    format!("main:{}", hex(&serde_json::to_vec(&serde_json::json!([schema, unkeyed(&stored["lazy"])])).expect("serializes")))
}

/// The digest of a stored lazy part, linked, named by where it is written.
fn linked_part(stored: serde_json::Value, hex: &dyn Fn(&[u8]) -> String) -> String {
    let part = &stored["resolved"];
    let mut schema: orbital_core::OrbitalSchema = serde_json::from_value(part["schema"].clone()).expect("a stored lazy part reads typed");
    orbital_core_eval::link::link(&mut schema).expect("a stored lazy part links");
    format!("{}:{}", part["orb_ref"].as_str().expect("a part names its file"), hex(&serde_json::to_vec(&serde_json::json!([schema, unkeyed(&part["lazy"])])).expect("serializes")))
}

#[test]
#[ignore = "tool: records the resolved bytes of the reference apps (P-086 R digest gate)"]
fn p_086_r_resolved_program_digests() {
    let root = almadar_root();
    let mut lines = Vec::new();
    for (name, rel) in REFERENCE_APPS {
        let (wall, digest) = resolve_wall(&root.join(rel));
        println!("{name}: resolved in {wall:?}");
        lines.push(format!("{name} {digest}"));
    }
    let recorded = lines.join("\n") + "\n";
    if let Ok(target) = std::env::var("P086_R_DIGESTS_WRITE") {
        std::fs::write(&target, &recorded).expect("writes the digests");
        return;
    }
    let baseline_file = std::env::var("P086_R_DIGESTS").expect("P086_R_DIGESTS_WRITE records, P086_R_DIGESTS compares");
    let baseline = std::fs::read_to_string(&baseline_file).expect("reads the recorded digests");
    let changed: Vec<&str> = lines
        .iter()
        .filter(|line| !baseline.lines().any(|b| b == line.as_str()))
        .map(|line| line.split(' ').next().unwrap_or(line))
        .collect();
    for line in lines.iter().filter(|line| changed.iter().any(|app| line.starts_with(&format!("{app} ")))) {
        let (app, parts) = line.split_once(' ').unwrap_or((line, ""));
        let before = baseline.lines().find_map(|b| b.strip_prefix(&format!("{app} "))).unwrap_or_default();
        let named = |part: &str| part.rsplit_once(':').map(|(name, _)| name.to_string()).unwrap_or_default();
        for part in parts.split('+').filter(|part| !before.split('+').any(|b| b == *part)) {
            println!("{app}: part differs: {}", named(part));
        }
    }
    assert!(changed.is_empty(), "resolved program digest changed for: {}", changed.join(", "));
}

#[test]
#[ignore = "tool: times a cold resolve per phase (P-086 R)"]
fn p_086_r_resolve_bench() {
    let app = std::env::var("P086_R_APP").map(PathBuf::from).unwrap_or_else(|_| almadar_root().join(REFERENCE_APPS[0].1));
    let (wall, _) = resolve_wall(&app);
    println!("cold resolve of {}: {wall:?}", app.display());
}

#[derive(Default)]
struct ShareCensus {
    bound: usize,
    inline: usize,
    bodies: std::collections::HashSet<usize>,
    inline_origins: std::collections::HashMap<(String, String), usize>,
}

fn census(schema: &orbital_core::OrbitalSchema, lazy: &[orbital_compiler::phases::lazy::ResolvedLazy], into: &mut ShareCensus) {
    use orbital_core::schema::TraitReference;
    for orbital in &schema.orbitals {
        for reference in &orbital.traits {
            match reference {
                TraitReference::Bound { body, .. } => {
                    into.bound += 1;
                    into.bodies.insert(std::sync::Arc::as_ptr(body) as usize);
                }
                TraitReference::Inline(definition) => {
                    into.inline += 1;
                    if let Some(origin) = &definition.source_declaration {
                        *into.inline_origins.entry((origin.trait_id.clone(), origin.fingerprint.clone())).or_default() += 1;
                    }
                }
                TraitReference::Reference { .. } => {}
            }
        }
    }
    for part in lazy {
        census(&part.schema, &part.lazy, into);
    }
}

#[test]
#[ignore = "tool: share rate and refusal reasons of the reference apps, resolved in-process (P-086 R)"]
fn p_086_r_share_rate() {
    orbital_cli::register_source_lowerer();
    let root = almadar_root();
    for (name, rel) in REFERENCE_APPS {
        let path = root.join(rel);
        let content = std::fs::read_to_string(&path).expect("reads the program");
        let schema = orbital_cli::parse_schema_auto_typed(&content, &path.display().to_string()).unwrap_or_else(|e| panic!("{name} parses: {}", e.describe()));
        let _ = orbital_core_eval::link::take_materialized();
        let options = orbital_compiler::CompilerOptions::from_env();
        let (resolved, lazy, refusals) = orbital_compiler::phases::lazy::resolve_program_with_path(schema, &options, Some(&path)).unwrap_or_else(|e| panic!("{name} resolves: {e}"));
        let mut seen = ShareCensus::default();
        census(&resolved, &lazy, &mut seen);
        let shareable_inline: usize = seen.inline_origins.values().filter(|n| **n >= 2).sum();
        println!("share {name}: bound={} inline={} bodies={} shareable_inline={shareable_inline}", seen.bound, seen.inline, seen.bodies.len());
        let mut histogram: Vec<_> = refusals.iter().collect();
        histogram.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for ((phase, reason), n) in histogram {
            println!("  {phase} {reason:?} = {n}");
        }
        let mut materialized = orbital_core_eval::link::take_materialized();
        materialized.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for ((file, line), n) in materialized {
            println!("  materialized {file}:{line} = {n}");
        }
    }
}

fn stored_program_of(program: &std::path::Path) -> (tempfile::TempDir, serde_json::Value) {
    let derived = tempfile::TempDir::new().expect("temp dir");
    assert_eq!(resolve_child(program, derived.path()), serde_json::json!({ "stored": true }), "{}", program.display());
    let path = walk(derived.path())
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("program-")))
        .expect("a stored program");
    let stored = orbital_core::blobs::blob_json(&std::fs::read(&path).expect("reads the stored program")).expect("a stored program reads back");
    (derived, stored)
}

#[test]
#[ignore = "tool: opens the stored program and its linked twin in a kernel and compares every route's page circuit (P-086 R16 Friday guest)"]
fn p_086_r_stored_and_linked_programs_open_the_same_pages() {
    let app = std::env::var("P086_R_APP").map(PathBuf::from).unwrap_or_else(|_| almadar_root().join(REFERENCE_APPS[0].1));
    let (_derived, stored) = stored_program_of(&app);
    let bound: orbital_core::OrbitalSchema = serde_json::from_value(stored["schema"].clone()).expect("a stored schema reads typed");
    let mut linked = bound.clone();
    orbital_core_eval::link::link(&mut linked).expect("the stored program links");
    let routes: Vec<String> = linked.orbitals.iter().flat_map(|o| o.pages.iter().flatten()).filter_map(|p| match p {
        orbital_core::schema::PageRef::Inline(page) => Some(page.path.clone()),
        _ => None,
    }).collect();
    println!("routes: {}", routes.len());
    let as_stored = orbital_core::embed::EmbeddedServer::new(bound, orbital_core::runtime::config::HostScheduler::CallingThread).expect("the stored program registers");
    let as_linked = orbital_core::embed::EmbeddedServer::new(linked, orbital_core::runtime::config::HostScheduler::CallingThread).expect("the linked program registers");
    let mut differing = Vec::new();
    for route in &routes {
        let (a, b) = (as_stored.page_circuit(None, Some(route)), as_linked.page_circuit(None, Some(route)));
        let (a, b) = (serde_json::to_value(a.expect("stored circuit")).unwrap(), serde_json::to_value(b.expect("linked circuit")).unwrap());
        println!("{route}: stored traits {} / linked traits {}", a["traits"].as_array().map_or(0, Vec::len), b["traits"].as_array().map_or(0, Vec::len));
        if a != b {
            differing.push(route.clone());
        }
    }
    assert!(differing.is_empty(), "page circuits differ for: {}", differing.join(", "));
}

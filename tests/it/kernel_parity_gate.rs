//! P-044: the `.lolo` kernel (std-kernel-dispatch) answers as the native kernel. `orb goldens --parity` plays each
//! case of a std replay-goldens file on both kernels through std's KernelParity. These files are the pinned subset a
//! kernel change is checked against here; the whole std corpus runs in std's T7 release gate (`scripts/gates/t7.sh`).

use super::language_data_preflight::{orb, project};
use std::path::PathBuf;

const PINNED: &[&str] = &[
    "agent/abilities.replay.goldens.json",
    "auth/dev-personas-identity.replay.goldens.json",
    "connect/conversation-outbox.replay.goldens.json",
    "dev/orb-stats.replay.goldens.json",
    "dev/review-pins.replay.goldens.json",
    "flow/job-runner-scheduler.replay.goldens.json",
    "store/storage.replay.goldens.json",
    "net/http-keyed.replay.goldens.json",
    "ui/rasm/stack.replay.goldens.json",
    "kernel/kernel-client.replay.goldens.json",
];

fn std_spec(rel: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../packages/almadar-std/behaviors/lolo/spec").join(rel);
    path.canonicalize().unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn played(rel: &str, parity: bool) -> (bool, String) {
    let dir = project(false);
    let file = std_spec(rel);
    let file = file.to_str().expect("a utf-8 path");
    let out = if parity { orb(dir.path(), &["goldens", "--parity", file]) } else { orb(dir.path(), &["goldens", file]) };
    let report = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), report)
}

#[test]
fn the_lolo_kernel_answers_as_the_native_kernel_on_the_pinned_std_goldens() {
    assert!(!PINNED.is_empty(), "no pinned goldens file");
    for rel in PINNED {
        let (ok, report) = played(rel, true);
        assert!(report.lines().any(|l| l.starts_with("pass  ")), "{rel}: no case was played on both kernels\n{report}");
        assert!(ok && !report.lines().any(|l| l.starts_with("fail  ")), "{rel}: the kernels differ\n{report}");
    }
}

#[test]
fn the_kernel_atoms_own_parity_fixtures_and_controls_hold() {
    let (ok, report) = played("kernel/kernel-dispatch.replay.goldens.json", false);
    assert!(ok && !report.lines().any(|l| l.starts_with("fail  ")), "std-kernel-dispatch's goldens fail\n{report}");
    assert!(report.lines().any(|l| l.starts_with("pass  control-")), "the controls were not played\n{report}");
}

mod recorded_schedule {
    use super::{orb, project, std_spec};
    use orbital_core::{OrbitalSchema, RuntimeEnvironment, Value};
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_runtime::kernel::schedule::{RecordedEntry, Schedule};
    use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, ViewerDispatch};
    use orbital_core_runtime::kernel::RuntimeKernel;
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    use orbital_core_runtime::os_host::OsHandles;
    use orbital_core_runtime::kernel::owners::OutcomeOwner;
    use orbital_core_runtime::resumable::{BlockingHost, DispatchError, DispatchOutcomes, IoRequest};
    use serde_json::{json, Value as Json};
    use std::sync::Arc;
    use std::time::Duration;

    const BOUND: Duration = Duration::from_secs(30);
    const FIXTURE: &str = "owners-messages-run-in-the-order-a-schedule-gives";

    /// The sessions fixture std-kernel-dispatch's schedule cases load: the case's KERNEL_LOAD step.
    fn load_step() -> Json {
        let file: Json = serde_json::from_str(&std::fs::read_to_string(std_spec("kernel/kernel-dispatch.replay.goldens.json")).unwrap()).unwrap();
        let case = file["cases"].as_array().unwrap().iter().find(|c| c["id"] == FIXTURE).expect("the schedule fixture case");
        let mut step = case["steps"][0].clone();
        assert_eq!(step["event"], "KERNEL_LOAD");
        step.as_object_mut().unwrap().remove("expect");
        step
    }

    fn begin(kernel: &Arc<RuntimeKernel>, session: &str) -> std::sync::mpsc::Receiver<Result<DispatchOutcomes, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (kernel, session) = (Arc::clone(kernel), session.to_string());
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some(session.as_str()));
            let start: DispatchStart = event_start("Ticker".into(), None, "STOP".into(), Value::Null, None, None, None);
            let result = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(session.clone()), None, start)) {
                Ok(reply) => reply.wait().map_err(|e| e.to_string()),
                Err(_) => Err("answered back to run in place".to_string()),
            };
            let _ = tx.send(result);
        });
        rx
    }

    fn ended(begun: std::sync::mpsc::Receiver<Result<DispatchOutcomes, String>>, what: &str) -> DispatchOutcomes {
        begun.recv_timeout(BOUND).unwrap_or_else(|_| panic!("{what} did not end within {BOUND:?}")).unwrap_or_else(|e| panic!("{what} failed: {e}"))
    }

    /// The native kernel runs s1, s2 and s3's STOP at once under a free picker, then s1's second STOP; what its schedule
    /// recorded, each entry with the outcomes of the message it ran.
    fn native_run(program: &Json) -> Vec<(RecordedEntry, DispatchOutcomes, Vec<OutcomeOwner>)> {
        let schema: OrbitalSchema = serde_json::from_value(program.clone()).unwrap();
        let store: Arc<dyn EntitySource> = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), orbital_core::KernelConfig::new(orbital_core::runtime::config::HostScheduler::CallingThread));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(OsHandles::default());
        handles.completions.set_sink(Arc::new(KernelCompletionSink::new(
            kernel.clone(),
            crate::common::answers(move |_: &_, request: &IoRequest| BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request)),
            Arc::new(|_: &_, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
        )));
        assert!(kernel.start_owners(), "the program's owners are served");
        let schedule = Schedule::new();
        schedule.pick_runnables();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "program");
        let at_once: Vec<_> = ["s1", "s2", "s3"].iter().map(|s| (s.to_string(), begin(&kernel, s))).collect();
        let mut outcomes: Vec<(String, DispatchOutcomes)> = at_once.into_iter().map(|(s, rx)| (format!("session:{s}"), ended(rx, &s))).collect();
        outcomes.push(("session:s1".to_string(), ended(begin(&kernel, "s1"), "s1's second STOP")));
        let recorded = schedule.recorded();
        drop(handles);
        assert_eq!(recorded.len(), 4, "one entry per message: {recorded:?}");
        let mut taken = vec![false; outcomes.len()];
        recorded
            .into_iter()
            .map(|entry| {
                let i = (0..outcomes.len()).find(|&i| !taken[i] && outcomes[i].0 == entry.process).unwrap_or_else(|| panic!("no dispatch for {entry:?}"));
                taken[i] = true;
                let session: std::sync::Arc<str> = std::sync::Arc::from(entry.process.trim_start_matches("session:"));
                let owners = kernel.outcome_owners_in(&outcomes[i].1, Some(&vec![Some(session); outcomes[i].1.len()]), &[0]);
                (entry, outcomes[i].1.clone(), owners)
            })
            .collect()
    }

    /// A goldens case for std-kernel-dispatch: the native kernel's mail (each session's messages in the order they were
    /// sent), the owners in the order the native schedule ran them, and each run expected to step as it stepped natively.
    fn replay_case(program_step: &Json, ran: &[(RecordedEntry, DispatchOutcomes, Vec<OutcomeOwner>)]) -> Json {
        let mut posts = Vec::new();
        for (seq, session) in ["s1", "s2", "s3", "s1"].iter().enumerate() {
            let owner = format!("session:{session}");
            posts.push(json!({ "id": owner, "trait": "Ticker", "event": "STOP", "payload": { "seq": seq, "owner": owner, "kind": "dispatch", "items": [{ "trait": "Ticker", "event": "STOP",
                "payload": {}, "seen": {}, "at": -1, "seed": true, "row": "", "completion": false, "src": "", "session": session, "asker": format!("u-{session}") }] } }));
        }
        let mut emits = Vec::new();
        let mut ran_payload = Vec::new();
        for (entry, outcomes, owners) in ran {
            assert_eq!(outcomes.len(), 1, "{entry:?} stepped one trait natively: {outcomes:?}");
            let (trait_name, step) = &outcomes[0];
            let owner = &owners[0];
            let outcome = json!([{ "trait": trait_name, "event": entry.event().expect("a named dispatch"), "from": step.previous_state, "to": step.new_state,
                "fired": step.executed, "owner": owner.class, "ownerId": owner.id, "crossing": owner.crossing }]);
            emits.push(json!({ "event": "KERNEL_RUN" }));
            emits.push(json!({ "event": "KERNEL_DISPATCHED", "payload": { "outcomes": outcome } }));
            ran_payload.push(json!({ "owner": entry.process, "kind": entry.message(), "outcomes": outcome }));
        }
        emits.push(json!({ "event": "KERNEL_SCHEDULED", "payload": { "ran": ran_payload, "missed": [], "mail": [] } }));
        let owners: Vec<&str> = ran.iter().map(|(entry, _, _)| entry.process.as_str()).collect();
        json!({ "id": "a-schedule-the-native-kernel-recorded-replays-to-the-same-outcomes", "steps": [
            program_step,
            { "trait": "KernelProcess", "event": "PROCESS_POST_MANY", "payload": { "guest": "guest-1", "posts": posts } },
            { "trait": "KernelDispatch", "event": "KERNEL_SCHEDULE", "payload": { "owners": owners },
              "expect": { "neverEmits": ["KERNEL_FAILED"], "emits": emits } }
        ] })
    }

    fn replayed(case: &Json) -> (bool, String) {
        let dir = project(false);
        let lolo = std_spec("kernel/kernel-dispatch.replay.goldens.json").parent().unwrap().parent().unwrap().parent().unwrap().to_path_buf();
        let root = dir.path().join("replay");
        std::fs::create_dir_all(root.join("spec/kernel")).unwrap();
        std::os::unix::fs::symlink(lolo.join("kernel"), root.join("kernel")).unwrap();
        let file = root.join("spec/kernel/recorded-schedule.replay.goldens.json");
        let golden = json!({ "atom": "kernel/atoms/std-kernel-dispatch.lolo", "trait": "KernelDispatch", "cases": [case] });
        std::fs::write(&file, serde_json::to_string_pretty(&golden).unwrap()).unwrap();
        let out = orb(dir.path(), &["goldens", file.to_str().unwrap()]);
        (out.status.success(), format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    // G-CROSS-993: three sessions' dispatches run at once on the native kernel, and the schedule it recorded, replayed on
    // the .lolo kernel over the same mail, steps each message as the native kernel stepped it.
    #[test]
    fn a_schedule_the_native_kernel_recorded_replays_on_the_lolo_kernel_to_the_same_outcomes() {
        let step = load_step();
        let ran = native_run(&step["payload"]["program"]);
        let (ok, report) = replayed(&replay_case(&step, &ran));
        assert!(ok && report.lines().any(|l| l.starts_with("pass  ")), "the .lolo kernel's replay differs from the native run\n{report}");
    }

    // Control: the same replay with s1's second STOP expected from a state it never held fails, so the gate reads the
    // .lolo kernel's steps.
    #[test]
    fn control_a_replay_expecting_a_step_the_native_kernel_did_not_take_fails() {
        let step = load_step();
        let mut ran = native_run(&step["payload"]["program"]);
        let last = ran.last_mut().unwrap();
        last.1[0].1.previous_state = format!("not-{}", last.1[0].1.previous_state);
        let (ok, report) = replayed(&replay_case(&step, &ran));
        assert!(!ok && report.lines().any(|l| l.starts_with("fail  ")), "a wrong expectation passed\n{report}");
    }
}

//! `orb <command> …`: an installed behavior in the `cli` topic that declares the inbound hook `cli-<command>` is the
//! command, resolved before `orb`'s own subcommands so a Rust variant cannot shadow a program. `orb` boots it, delivers
//! `{ argv, cwd }` to that hook as JSON, prints the answer's body and exits with the answer's status class
//! (EXEC-INBOUND-1; the answer may come from a dispatch the handler's keyed completions cause,
//! `orbital_shell_rust::host::Host::deliver_inbound_awaiting`).

use orbital_shell_rust::host::run::{hold, stop_on_signal};
use std::path::{Path, PathBuf};

/// The hook a command's program declares.
pub(crate) fn hook_name(command: &str) -> String {
    format!("cli-{command}")
}

/// The process exit code of an answer's status: 0 for 2xx, 2 for 4xx (the caller's input was refused), else 1.
pub(crate) fn exit_code(status: u16) -> i32 {
    match status {
        200..=299 => 0,
        400..=499 => 2,
        _ => 1,
    }
}

/// The process exit code of an answer: its own `exit` when the program declared one, else [`exit_code`] of its status.
pub(crate) fn answer_exit_code(answer: &orbital_core::runtime::inbound::InboundAnswer) -> i32 {
    answer.exit.unwrap_or_else(|| exit_code(answer.status))
}

/// A command line resolved to an installed program: `orb <command…> <argv…>` runs `program` on the hook `cli-<command>`.
#[derive(Debug)]
pub(crate) struct ProgramCommand {
    pub(crate) program: PathBuf,
    pub(crate) command: String,
    pub(crate) argv: Vec<String>,
}

use orbital_core::runtime::inbound::{reserved_cli_word as reserved_word_of, RESERVED_CLI_WORDS as RESERVED_COMMANDS};

/// The package words: std's packages program answers all four on the one hook `cli-packages`, and reads the word
/// itself from the first argument.
const PACKAGE_WORDS: &[&str] = &["update", "add", "remove", "list"];
const PACKAGES_COMMAND: &str = "packages";

fn package_word(args: &[String]) -> bool {
    args.first().is_some_and(|first| PACKAGE_WORDS.contains(&first.as_str()))
}

/// What bare `orb` runs: the program declaring `cli-launchpad`, else `orb`'s help.
const BARE_COMMAND: &str = "launchpad";

/// The commands `args` (argv after the binary) may name, in the order they are tried: `w1 w2 …` is `w1-w2` with
/// `…`, then `w1` with `w2 …`; a leading flag names none; no words name [`BARE_COMMAND`].
fn command_candidates(args: &[String]) -> Vec<(String, &[String])> {
    let is_word = |a: &String| !a.starts_with('-');
    match args {
        [first, second, rest @ ..] if is_word(first) && is_word(second) => {
            vec![
                (format!("{first}-{second}"), rest),
                (first.clone(), &args[1..]),
            ]
        }
        [first, rest @ ..] if is_word(first) => vec![(first.clone(), rest)],
        [] => vec![(BARE_COMMAND.to_string(), args)],
        _ => Vec::new(),
    }
}

/// The installed program `args` names, if any (see [`command_candidates`]); `None` leaves the line to `orb`'s own
/// subcommands. A reserved word goes to them without reading any package.
pub(crate) fn resolve_program_command(
    args: &[String],
    cwd: &Path,
    user_store: &Path,
) -> anyhow::Result<Option<ProgramCommand>> {
    if args
        .first()
        .is_some_and(|first| RESERVED_COMMANDS.contains(&first.as_str()))
    {
        return Ok(None);
    }
    let candidates = if package_word(args) {
        vec![(PACKAGES_COMMAND.to_string(), args)]
    } else {
        command_candidates(args)
    };
    if candidates.is_empty() {
        return Ok(None);
    }
    let programs = cli_programs(cwd, user_store)?;
    for (command, argv) in &candidates {
        if let Some(program) = programs.declaring(&hook_name(command))? {
            return Ok(Some(ProgramCommand {
                program,
                command: command.clone(),
                argv: argv.to_vec(),
            }));
        }
    }
    if let Some((group, _)) = candidates.last().filter(|_| !args.is_empty()) {
        if let Some(refusal) = programs.group_refusal(group) {
            anyhow::bail!(refusal);
        }
    }
    programs.unanswered(
        &candidates
            .iter()
            .map(|(command, _)| hook_name(command))
            .collect::<Vec<_>>(),
    )?;
    Ok(None)
}

/// The refusal for a command word no installed program declares and the bootloader does not carry: orb's commands
/// live in std, so a missing std reads as a missing command, never as clap's unknown subcommand.
pub(crate) fn not_installed(args: &[String]) -> Option<String> {
    use clap::CommandFactory;
    let word = args.first().filter(|w| !w.starts_with('-'))?;
    if package_word(args) {
        return Some(format!(
            "ORB_COMMAND_NOT_INSTALLED: `orb {word}` is not a bootloader command and no installed program declares `{}`; orb's commands ship in @almadar/std, which the installer puts in the user store",
            hook_name(PACKAGES_COMMAND)
        ));
    }
    if crate::Cli::command().find_subcommand(word).is_some() {
        return None;
    }
    Some(format!(
        "ORB_COMMAND_NOT_INSTALLED: `orb {word}` is not a bootloader command and no installed program declares `{}`; orb's commands ship in @almadar/std — run `orb update` to install it",
        hook_name(word)
    ))
}

/// The installed program in a `cli` topic that declares the hook `cli-<command>`, from the behavior packages resolved
/// from `cwd` and then `user_store`. More than one is an error that names them.
#[cfg(test)]
fn find_command_program(
    command: &str,
    cwd: &Path,
    user_store: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let programs = cli_programs(cwd, user_store)?;
    let hook = hook_name(command);
    let found = programs.declaring(&hook)?;
    if found.is_none() {
        programs.unanswered(std::slice::from_ref(&hook))?;
    }
    Ok(found)
}

/// The installed `cli`-topic programs, indexed by the hooks their app header declares (parsed, not lowered: a program
/// that fails to lower still owns its command and reports the failure when that command runs). A program whose header
/// cannot be parsed, or which declares a reserved word, owns no command; it is reported by a lookup no program answers.
struct CliPrograms {
    declared: Vec<(PathBuf, Vec<String>)>,
    unusable: Vec<String>,
}

impl CliPrograms {
    fn declaring(&self, hook: &str) -> anyhow::Result<Option<PathBuf>> {
        let mut found: Vec<&PathBuf> = self
            .declared
            .iter()
            .filter(|(_, hooks)| hooks.iter().any(|h| h == hook))
            .map(|(p, _)| p)
            .collect();
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop().cloned()),
            _ => anyhow::bail!(
                "more than one installed program declares `{hook}`: {}",
                found
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// The refusal for a command word that is no command itself but the prefix of declared ones (`cli-behaviors-catalog`
    /// makes `behaviors` a group): it lists the subcommands those hooks declare.
    fn group_refusal(&self, word: &str) -> Option<String> {
        let prefix = format!("{}-", hook_name(word));
        let mut subcommands: Vec<&str> = self
            .declared
            .iter()
            .flat_map(|(_, hooks)| hooks.iter())
            .filter_map(|hook| hook.strip_prefix(prefix.as_str()))
            .collect();
        subcommands.sort_unstable();
        subcommands.dedup();
        (!subcommands.is_empty()).then(|| {
            format!(
                "`orb {word}` is a command group, not a command: name one of its subcommands: {}",
                subcommands.join(", ")
            )
        })
    }

    /// Fails naming every unusable program, any of which may be the one meant to declare one of `hooks`.
    fn unanswered(&self, hooks: &[String]) -> anyhow::Result<()> {
        if self.unusable.is_empty() {
            return Ok(());
        }
        let hooks = hooks
            .iter()
            .map(|hook| format!("`{hook}`"))
            .collect::<Vec<_>>()
            .join(" or ");
        anyhow::bail!(
            "no installed program declares {hooks}, and these `cli` programs declare no command:\n{}",
            self.unusable.join("\n")
        )
    }
}

fn cli_programs(cwd: &Path, user_store: &Path) -> anyhow::Result<CliPrograms> {
    let packages = orbital_core::behavior_packages::discover(cwd, user_store)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut programs = CliPrograms {
        declared: Vec::new(),
        unusable: Vec::new(),
    };
    for package in &packages {
        let files = orbital_core::behavior_index::indexed_files(package, &orbital_core::read_set::ReadRecorder::new())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        for file in files.iter().filter(|file| file.topic() == "cli") {
            let Some(path) =
                orbital_core::behavior_index::lolo_path_of(package, file).filter(|p| p.is_file())
            else {
                continue;
            };
            let source = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
            let hooks = match orbital_lolo::parse_app_header(&source) {
                Ok(header) => header.inbound,
                Err(inner) => {
                    programs.unusable.push(
                        orbital_lolo::LoloError::Parse {
                            path: path.display().to_string(),
                            inner,
                        }
                        .render(),
                    );
                    continue;
                }
            };
            if let Some((hook, word)) = hooks
                .iter()
                .find_map(|hook| reserved_word_of(hook).map(|word| (hook, word)))
            {
                programs.unusable.push(format!(
                    "{} declares `{hook}`, but `{word}` is a reserved `orb` command no program can take",
                    path.display()
                ));
                continue;
            }
            programs.declared.push((path, hooks));
        }
    }
    Ok(programs)
}

/// A command program's answer: the process exit code of its status, the body for stdout and the `stderr` text, if any.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CommandAnswer {
    pub(crate) code: i32,
    pub(crate) body: String,
    pub(crate) stderr: Option<String>,
    /// The answer's declared headers; `orb-run` hands a program back to the bootloader to run (see [`run_handoff`]).
    pub(crate) headers: std::collections::BTreeMap<String, String>,
}

impl CommandAnswer {
    /// The body on `stdout` and the `stderr` text on `stderr`, each as a line when not empty.
    pub(crate) fn write_to(
        &self,
        stdout: &mut dyn std::io::Write,
        stderr: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        if !self.body.is_empty() {
            writeln!(stdout, "{}", self.body)?;
        }
        match self.stderr.as_deref() {
            Some(text) if !text.is_empty() => writeln!(stderr, "{text}"),
            _ => Ok(()),
        }
    }
}

/// Run `program` as `orb <command> <argv…>`: its answer, with the exit code of its status.
pub(crate) fn run_command_program(
    program: &Path,
    command: &str,
    argv: &[String],
    cwd: &Path,
) -> anyhow::Result<CommandAnswer> {
    let slot = crate::commands::dev::AnswerSlot::of(program, command, argv, cwd);
    if let Some(answer) = slot.as_ref().and_then(crate::commands::dev::AnswerSlot::current) {
        return Ok(answer);
    }
    let settings = crate::commands::dev::AnswerSlot::settings();
    let orb = std::env::current_exe().ok().and_then(|orb| Some((orbital_core::read_set::stamp(&orb)?, orb)));
    let reads = orbital_core::read_set::ReadRecorder::new();
    reads.begin();
    let resolved = crate::commands::dev::resolve_command_to_temp(program, &reads)?;
    let keeps = states_kept(&resolved.path())?;
    let results = match (&slot, &orb) {
        (Some(slot), Some((began, orb))) if keeps && orbital_core::read_set::stamp(orb).as_ref() == Some(began) => slot
            .results(&resolved.path(), began)
            .inspect_err(|error| tracing::debug!(target: "almadar:cli:resolve-cache", %error, "kept results not read"))
            .ok(),
        _ => None,
    };
    let host = keeps.then(|| {
        match orb {
            Some((began, orb)) => {
                reads.note(&orb);
                if orbital_core::read_set::stamp(&orb).as_ref() != Some(&began) {
                    reads.note_unrepeatable("an orb replaced while it ran");
                }
            }
            None => reads.note_unrepeatable("an orb that cannot name its own binary"),
        }
        std::sync::Arc::new(crate::commands::program_host::RecordedProgramHost { reads: reads.clone(), running: Default::default() })
    });
    let runtime = boot_resolved_command(&resolved, None, host.as_ref(), results.clone())?;
    let answer = answer_command(&runtime, command, argv, cwd);
    match (answer.headers.get(KEPT_HEADER).map(String::as_str), host) {
        (Some(KEPT_BY_READS), Some(host)) => {
            if host.running.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                reads.note_unrepeatable("a program op still running");
            }
            if let Some(slot) = slot {
                if let Some(results) = &results {
                    slot.keep_results(results);
                }
                slot.keep(&answer, settings, reads.end());
            }
        }
        (Some(stated), _) => tracing::warn!(target: orbital_core::logging::ns::CLI, command, stated, "orb-kept: only `reads` is known, the answer is not kept"),
        (None, _) => {}
    }
    Ok(answer)
}

/// Whether the resolved command program at `path` writes the [`KEPT_HEADER`] anywhere: one that never does is not recorded.
fn states_kept(path: &Path) -> anyhow::Result<bool> {
    Ok(std::fs::read_to_string(path)?.contains(KEPT_HEADER))
}

/// A command's program states with this header on an answer that the answer rests only on what the command read, so the
/// same command line is answered from the store while none of it changed.
const KEPT_HEADER: &str = "orb-kept";
const KEPT_BY_READS: &str = "reads";

/// [`run_command_program`] with the program's grants and paths anchored at `anchors` instead of this process's.
#[cfg(test)]
pub(crate) fn run_command_program_anchored(
    program: &Path,
    command: &str,
    argv: &[String],
    cwd: &Path,
    anchors: Option<orbital_core::runtime::os_host::OsAnchors>,
) -> anyhow::Result<CommandAnswer> {
    let runtime = boot_command_program(program, anchors)?;
    Ok(answer_command(&runtime, command, argv, cwd))
}

#[cfg(test)]
fn boot_command_program(
    program: &Path,
    anchors: Option<orbital_core::runtime::os_host::OsAnchors>,
) -> anyhow::Result<std::sync::Arc<orbital_shell_rust::host::Host>> {
    boot_resolved_command(&crate::commands::dev::resolve_command_to_temp(program, &Default::default())?, anchors, None, None)
}

/// Boots a resolved command program; with `recorded` the host and that program port record what it reads.
fn boot_resolved_command(
    resolved: &crate::commands::dev::ResolvedProgram,
    anchors: Option<orbital_core::runtime::os_host::OsAnchors>,
    recorded: Option<&std::sync::Arc<crate::commands::program_host::RecordedProgramHost>>,
    kept_results: Option<std::sync::Arc<orbital_core::evaluator::kept_results::KeptResults>>,
) -> anyhow::Result<std::sync::Arc<orbital_shell_rust::host::Host>> {
    let host = orbital_shell_rust::host::SubstratePort(match recorded {
        Some(recorded) => std::sync::Arc::clone(recorded) as std::sync::Arc<dyn orbital_core::effects::executor::SubstrateHandler>,
        None => std::sync::Arc::new(crate::commands::program_host::ProgramHost),
    });
    let config = orbital_shell_rust::host::HostConfig {
        substrate: Some(host),
        anchors,
        reads: recorded.map(|recorded| recorded.reads.clone()),
        kept_results,
        halves: orbital_core::runtime::config::ProgramHalves::Whole,
        ..orbital_shell_rust::host::HostConfig::default()
    };
    orbital_shell_rust::host::boot::boot_file_with(
        &resolved.path(),
        &std::env::vars().collect(),
        false,
        config,
    )
}

fn answer_command(
    runtime: &orbital_shell_rust::host::Host,
    command: &str,
    argv: &[String],
    cwd: &Path,
) -> CommandAnswer {
    let body = serde_json::json!({ "argv": argv, "cwd": cwd.display().to_string(), "orb": format!("orb {}", crate::version_line()) }).to_string();
    let answer = runtime.deliver_inbound_awaiting(
        &hook_name(command),
        [("content-type", "application/json")],
        &body,
        None,
    );
    CommandAnswer {
        code: answer_exit_code(&answer),
        body: answer.body,
        stderr: answer.stderr,
        headers: answer.headers.unwrap_or_default(),
    }
}

/// The daily updates-available notice: after a command, the installed program declaring `cli-notice`
/// (`std-orb-update-notice`) is run with `argv` (`record` after `orb update` stamps the cache) and its answer's
/// `stderr` line printed. The program owns the cache, the opt-outs and the registry lookup; a missing or failing
/// notice never fails the command it follows.
/// The notice's arguments after a command that answered 0: `record` after a command that changed the installed packages
/// (`update`, `add`, `remove`), so the notice's update record is stamped fresh instead of announcing what was just
/// installed; nothing otherwise.
pub(crate) fn notice_argv(argv: &[String]) -> Vec<String> {
    match argv.first().map(String::as_str) {
        Some("update" | "add" | "remove") => vec!["record".to_string()],
        _ => Vec::new(),
    }
}

pub(crate) fn update_notice(argv: &[String], cwd: &Path, user_store: &Path) {
    const COMMAND: &str = "notice";
    let program = match cli_programs(cwd, user_store).and_then(|programs| programs.declaring(&hook_name(COMMAND))) {
        Ok(Some(program)) => program,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(target: orbital_core::logging::ns::CLI, %error, "update notice: no program resolved");
            return;
        }
    };
    match run_command_program(&program, COMMAND, argv, cwd) {
        Ok(answer) if answer.code == 0 => {
            if let Some(text) = answer.stderr.as_deref().filter(|text| !text.is_empty()) {
                eprintln!("{text}");
            }
        }
        Ok(answer) => tracing::warn!(target: orbital_core::logging::ns::CLI, code = answer.code, body = %answer.body, "update notice refused"),
        Err(error) => tracing::warn!(target: orbital_core::logging::ns::CLI, %error, "update notice failed"),
    }
}

/// Where this user's compiled islands are kept (`~/.orb/cache/islands`); none without a usable home.
fn islands_cache_dir() -> Option<std::path::PathBuf> {
    orbital_core::runtime::os_host::OsAnchors::of_process().home.map(|home| home.join(".orb").join("cache").join("islands"))
}

/// `orb run <program>`, booted: the program on the substrate host, `INIT` mounted on every trait.
pub(crate) fn boot_run(
    program: &Path,
    trace: bool,
) -> anyhow::Result<std::sync::Arc<orbital_shell_rust::host::Host>> {
    let resolved = crate::commands::dev::resolve_to_temp(program)?;
    let host = orbital_shell_rust::host::SubstratePort(std::sync::Arc::new(
        crate::commands::program_host::ProgramHost,
    ));
    let config = orbital_shell_rust::host::HostConfig {
        substrate: Some(host),
        compile_islands: islands_cache_dir(),
        halves: orbital_core::runtime::config::ProgramHalves::Whole,
        ..orbital_shell_rust::host::HostConfig::default()
    };
    let runtime = orbital_shell_rust::host::boot::boot_file_with(
        &resolved.path(),
        &std::env::vars().collect(),
        trace,
        config,
    )?;
    orbital_shell_rust::host::run::mount_init(
        &runtime,
        orbital_shell_rust::host::run::ProtocolSide::Process,
    )
    .map_err(|e| anyhow::anyhow!("INIT: {e}"))?;
    Ok(runtime)
}

/// `orb run <program>`: boot it, hold it while it has open calls, stop cleanly on SIGINT/SIGTERM.
pub(crate) fn run_program(program: &Path) -> anyhow::Result<()> {
    let stop = stop_on_signal()?;
    let runtime = boot_run(program, false)?;
    hold(&runtime, &stop);
    Ok(())
}

/// Whether the program declares an endpoint the server side serves (a page whose protocol is served by the server,
/// `http` today), so it is served as written instead of composed with std-http-server.
pub(crate) fn declares_server_endpoint(schema: &orbital_core::OrbitalSchema) -> bool {
    schema.orbitals.iter().flat_map(|o| o.pages.iter().flatten()).any(|page| match page {
        orbital_core::schema::PageRef::Inline(page) => page.protocol.as_deref().and_then(orbital_core::protocols::protocol_after_preflight)
            .is_some_and(|spec| spec.side == orbital_core::protocols::ProtocolSide::Server),
        _ => false,
    })
}

/// Run the program a cli command handed back (`orb-run` in its answer's headers), as the bootloader runs every program.
/// `orb-run: server` boots the composed app in the body as `orb serve` does: its lazy files beside `orb-app`, `INIT` mounted on the server side, held until a signal.
/// Takes the answer by value: its body is the whole resolved program as text, freed once parsed rather than held for
/// the server's lifetime.
pub(crate) fn run_handoff(answer: CommandAnswer) -> anyhow::Result<()> {
    let CommandAnswer { body, headers, .. } = answer;
    let header = |name: &str| headers.get(name).map(String::as_str);
    match header("orb-run") {
        Some("server") => {}
        other => {
            anyhow::bail!("orb-run: no hand-off named {other:?}; the bootloader runs `server`")
        }
    }
    let app = header("orb-app").ok_or_else(|| {
        anyhow::anyhow!("orb-run: server needs orb-app, the resolved app its lazy files sit beside")
    })?;
    let unconnected_session_expiry = session_expiry(header("orb-session-expiry-minutes"))?;
    if let Some(levels) = header("orb-log-levels") {
        orbital_core::logging::declare_levels(levels)
            .map_err(|e| anyhow::anyhow!("orb-run: server: orb-log-levels: {e}"))?;
    }
    let (body, rows) = handoff_body(body, header("orb-rows"))?;
    let schema: orbital_core::OrbitalSchema = orbital_core::json_value::program_from_json(body.as_bytes())
        .map_err(|e| anyhow::anyhow!("orb-run: server: the body is not a program: {e}"))?;
    drop(body);
    let host = orbital_shell_rust::host::SubstratePort(std::sync::Arc::new(
        crate::commands::program_host::ProgramHost,
    ));
    let stop = stop_on_signal()?;
    let runtime = orbital_shell_rust::host::boot::boot_app(
        schema,
        Path::new(app),
        &std::env::vars().collect(),
        false,
        orbital_shell_rust::host::boot::ServedApp {
            port: host,
            unconnected_session_expiry,
            compile_islands: islands_cache_dir(),
            rows,
        },
    )?;
    orbital_shell_rust::host::run::mount_init(
        &runtime,
        orbital_shell_rust::host::run::ProtocolSide::Server,
    )
    .map_err(|e| anyhow::anyhow!("INIT: {e}"))?;
    hold(&runtime, &stop);
    Ok(())
}

/// The hand-off's body: the program text itself, or with `orb-rows: body` a JSON object `{ "program": <the program text>, "rows": [{ entity, rows }] }`
/// whose rows are the planned mock dataset the booted program starts with; a header naming another shape is refused.
fn handoff_body(body: String, rows_header: Option<&str>) -> anyhow::Result<(String, Option<orbital_core::Value>)> {
    match rows_header {
        None => Ok((body, None)),
        Some("body") => {
            #[derive(serde::Deserialize)]
            struct Seeded {
                program: String,
                rows: orbital_core::Value,
            }
            let Seeded { program, rows } = orbital_core::json_value::from_json_str(&body)
                .map_err(|e| anyhow::anyhow!("orb-run: server: orb-rows: body: the body is not {{ program, rows }}: {e}"))?;
            Ok((program, Some(rows)))
        }
        Some(other) => anyhow::bail!("orb-run: server: orb-rows {other:?} is not a shape the hand-off carries; `body` is"),
    }
}

/// The hand-off's `orb-session-expiry-minutes`: how long a session whose live stream never opened may stay quiet
/// (EXEC-DIST-9); no header declares none.
fn session_expiry(minutes: Option<&str>) -> anyhow::Result<Option<std::time::Duration>> {
    let Some(minutes) = minutes else { return Ok(None) };
    minutes
        .parse::<u64>()
        .ok()
        .filter(|minutes| *minutes > 0)
        .map(|minutes| Some(std::time::Duration::from_secs(minutes * 60)))
        .ok_or_else(|| anyhow::anyhow!("orb-run: server: orb-session-expiry-minutes {minutes:?} is not a whole number of minutes above 0"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_hand_offs_seeded_body_splits_into_the_program_text_and_its_rows() {
        let body = serde_json::json!({ "program": "{\"name\":\"a\"}", "rows": [{ "entity": "Note", "rows": [{ "id": "n1" }] }] }).to_string();
        let (program, rows) = super::handoff_body(body, Some("body")).unwrap();
        assert_eq!(program, "{\"name\":\"a\"}");
        assert!(matches!(rows, Some(orbital_core::Value::Array(_))));
    }

    #[test]
    fn control_a_hand_off_with_no_rows_header_keeps_its_body_and_has_no_rows() {
        let (program, rows) = super::handoff_body("{\"name\":\"a\"}".into(), None).unwrap();
        assert_eq!(program, "{\"name\":\"a\"}");
        assert!(rows.is_none());
    }

    #[test]
    fn edge_a_seeded_body_missing_its_rows_or_an_unknown_rows_header_is_refused() {
        assert!(super::handoff_body("{\"program\":\"x\"}".into(), Some("body")).is_err());
        assert!(super::handoff_body("x".into(), Some("file")).is_err());
    }

    #[test]
    fn the_hand_offs_session_expiry_minutes_become_the_hosts_expiry() {
        assert_eq!(super::session_expiry(Some("30")).unwrap(), Some(std::time::Duration::from_secs(1800)));
    }

    #[test]
    fn control_no_session_expiry_header_declares_none() {
        assert_eq!(super::session_expiry(None).unwrap(), None);
    }

    #[test]
    fn edge_a_session_expiry_of_zero_or_not_a_number_is_refused() {
        assert!(super::session_expiry(Some("0")).is_err());
        assert!(super::session_expiry(Some("soon")).is_err());
    }

    use super::*;
    use orbital_shell_rust::host::run::{RunEnd, RUN_ENTITY};

    const ECHO: &str = r#"app fake-echo [
  version: "1.0.0",
  inbound: ["cli-echo"],
  description: "Answers the arguments it was given, joined by spaces."
]

orbital EchoOrbital {
  type EchoArgs = { argv : [string]!, cwd : string! }

  entity EchoRun [runtime] {
    id : string!
  }

  trait Echo -> EchoRun {
    initial: ready

    state ready {
      INIT -> ready
      ECHO_CALLED -> ready when (= (array/len (object/get (json/parse @payload.rawBody EchoArgs) "argv")) 0)
        (emit ECHO_ANSWERED { status: 400, body: "usage: orb echo <words>" })
      ECHO_CALLED -> ready when (> (array/len (object/get (json/parse @payload.rawBody EchoArgs) "argv")) 0)
        (emit ECHO_ANSWERED { status: 200, body: (str/join (object/get (json/parse @payload.rawBody EchoArgs) "argv") " ") })
    }

    listens {
      ECHO_CALLED -> inbound "cli-echo" answers ECHO_ANSWERED {
        headers : Map string string
        rawBody : string
      }
    }

    emits {
      ECHO_ANSWERED -> internal { status : number! body : string! }
    }
  }

  page boot as EchoStart -> Echo
}
"#;

    fn project(name: &str, topic: &str) -> (PathBuf, PathBuf) {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| {
            crate::lower_lolo_file(path, loader.reads())
        });
        let root =
            std::env::temp_dir().join(format!("orb-program-command-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("project/node_modules/@fake/cli");
        let dir = package.join("behaviors/lolo").join(topic).join("atoms");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            package.join("package.json"),
            r#"{ "name": "@fake/cli", "version": "1.0.0", "orb": { "prefix": "fake", "source": "behaviors/lolo", "language": "*" } }"#,
        )
        .unwrap();
        std::fs::write(dir.join("fake-echo.lolo"), ECHO).unwrap();
        let core = root.join("project/node_modules/@almadar/core");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::write(
            core.join("package.json"),
            r#"{ "name": "@almadar/core", "version": "10.1.0", "orbLanguage": { "version": "1.7.0" } }"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("store")).unwrap();
        (root.join("project"), root.join("store"))
    }

    #[test]
    fn a_program_with_an_http_page_declares_its_server_and_a_routes_only_program_does_not() {
        let program = |pages: serde_json::Value| -> orbital_core::OrbitalSchema {
            orbital_core::json_value::from_json_value(&serde_json::json!({ "name": "p", "orbitals": [{ "name": "O", "entity": { "name": "E", "fields": [] }, "traits": [], "pages": pages }] })).unwrap()
        };
        let http = program(serde_json::json!([{ "name": "Api", "path": "", "protocol": "http", "address": { "host": "127.0.0.1", "port": 8080, "path": "/" }, "traits": [{ "ref": "T" }] }]));
        assert!(declares_server_endpoint(&http));
        let routes = program(serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "T" }] }]));
        assert!(!declares_server_endpoint(&routes), "control: a route is the client's");
        let boot = program(serde_json::json!([{ "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "T" }] }]));
        assert!(!declares_server_endpoint(&boot), "control: a boot page is not a server endpoint");
    }

    #[test]
    fn the_status_class_is_the_exit_code() {
        assert_eq!([200, 201, 299].map(exit_code), [0, 0, 0]);
        assert_eq!([400, 404, 422].map(exit_code), [2, 2, 2]);
        assert_eq!([500, 503, 100, 302].map(exit_code), [1, 1, 1, 1]);
    }

    #[test]
    fn the_update_notice_runs_the_installed_notice_program_and_is_silent_without_one() {
        let (cwd, store) = project("notice", "cli");
        assert!(
            find_command_program("notice", &cwd, &store).unwrap().is_none(),
            "control: no program declares cli-notice yet"
        );
        update_notice(&["record".into()], &cwd, &store);
        with_programs(&cwd, &["cli-notice"]);
        let program = find_command_program("notice", &cwd, &store).unwrap().expect("the notice program is found");
        let answer = run_command_program(&program, "notice", &["record".into()], &cwd).unwrap();
        assert_eq!((answer.code, answer.body.as_str()), (0, "record"));
        update_notice(&["record".into()], &cwd, &store);
    }

    #[test]
    fn a_command_programs_host_is_freed_once_it_has_answered() {
        let (cwd, store) = project("freed", "cli");
        let program = find_command_program("echo", &cwd, &store).unwrap().expect("the cli program is found");
        let runtime = boot_command_program(&program, None).unwrap();
        let host = std::sync::Arc::downgrade(&runtime);
        let answer = answer_command(&runtime, "echo", &["hi".into()], &cwd);
        assert_eq!(answer.body, "hi");
        drop(runtime);
        assert!(host.upgrade().is_none(), "nothing may keep the command program's host alive after it answered");
    }

    #[test]
    fn control_a_held_command_host_is_still_alive() {
        let (cwd, store) = project("held", "cli");
        let program = find_command_program("echo", &cwd, &store).unwrap().expect("the cli program is found");
        let runtime = boot_command_program(&program, None).unwrap();
        let host = std::sync::Arc::downgrade(&runtime);
        answer_command(&runtime, "echo", &["hi".into()], &cwd);
        assert!(host.upgrade().is_some());
    }

    #[test]
    fn a_cli_program_declaring_the_hook_is_the_command_and_runs_with_its_arguments() {
        let (cwd, store) = project("found", "cli");
        let program = find_command_program("echo", &cwd, &store)
            .unwrap()
            .expect("the cli program is found");
        assert!(
            program.ends_with("cli/atoms/fake-echo.lolo"),
            "{}",
            program.display()
        );
        assert_eq!(
            find_command_program("nope", &cwd, &store).unwrap(),
            None,
            "control: no program declares cli-nope"
        );
        let CommandAnswer {
            code, body: out, ..
        } = run_command_program(&program, "echo", &["hello".into(), "world".into()], &cwd).unwrap();
        assert_eq!((code, out.as_str()), (0, "hello world"));
        let CommandAnswer {
            code, body: out, ..
        } = run_command_program(&program, "echo", &[], &cwd).unwrap();
        assert_eq!(
            (code, out.as_str()),
            (2, "usage: orb echo <words>"),
            "a refused input is exit 2 with its message"
        );
    }

    fn with_stderr_program(cwd: &Path) {
        let dir = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms");
        let source = ECHO
            .replace("cli-echo", "cli-warn")
            .replace(
                r#"{ status: 400, body: "usage: orb echo <words>" }"#,
                r#"{ status: 400, body: "", stderr: "usage: orb warn <words>" }"#,
            )
            .replace(
                "{ status : number! body : string! }",
                "{ status : number! body : string! stderr : string }",
            );
        std::fs::write(dir.join("fake-warn.lolo"), source).unwrap();
    }

    fn with_exit_program(cwd: &Path, exit: &str) {
        let dir = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms");
        let source = ECHO
            .replace("cli-echo", "cli-code")
            .replace(
                r#"{ status: 400, body: "usage: orb echo <words>" }"#,
                &format!(r#"{{ status: 200, body: "partial"{exit} }}"#),
            )
            .replace(
                "{ status : number! body : string! }",
                "{ status : number! body : string! exit : number }",
            );
        std::fs::write(dir.join("fake-code.lolo"), source).unwrap();
    }

    #[test]
    fn a_program_answering_exit_3_exits_3() {
        let (cwd, store) = project("exit3", "cli");
        with_exit_program(&cwd, ", exit: 3");
        let program = find_command_program("code", &cwd, &store).unwrap().expect("found");
        let answer = run_command_program(&program, "code", &[], &cwd).unwrap();
        assert_eq!((answer.code, answer.body.as_str()), (3, "partial"));
    }

    #[test]
    fn control_a_program_answering_without_exit_keeps_the_status_mapping() {
        let (cwd, store) = project("exit-none", "cli");
        with_exit_program(&cwd, "");
        let program = find_command_program("code", &cwd, &store).unwrap().expect("found");
        let answer = run_command_program(&program, "code", &[], &cwd).unwrap();
        assert_eq!(answer.code, 0, "status 200 with no exit is 0");
    }

    /// Answers the text of the file it is given and when it ran, so a run is told from an answer kept from an earlier one.
    const READER: &str = r#"app fake-reader [
  version: "1.0.0",
  inbound: ["cli-reader"],
  fs: { "/**": [read] },
  description: "Answers the text of the file it is given and the instant it ran."
]

orbital ReaderOrbital {
  type ReaderArgs = { argv : [string]!, cwd : string! }

  entity ReaderRun [runtime] {
    id : string!
    path : string = ""
  }

  trait Reader -> ReaderRun {
    initial: ready

    state ready {
      INIT -> ready
      READER_CALLED -> reading
        (set @entity.path (default (array/first (object/get (json/parse @payload.rawBody ReaderArgs) "argv")) ""))
        (os/read-file (default (array/first (object/get (json/parse @payload.rawBody ReaderArgs) "argv")) "") { key: "text" emit: { success: READER_TEXT, failure: READER_UNREAD } })
    }

    state reading {
      INIT -> reading
      READER_TEXT -> ready
        (emit READER_ANSWERED { status: 200, body: (str/concat (default (bytes/to-string @payload.value.data) "") " at " @now)HEADERS })
      READER_UNREAD -> ready
        (emit READER_ANSWERED { status: 500, body: (str/concat "unread at " @now)HEADERS })
    }

    listens {
      READER_CALLED -> inbound "cli-reader" answers READER_ANSWERED {
        headers : Map string string
        rawBody : string!
      }
      READER_TEXT { value : { data : bytes! }! }
      READER_UNREAD { error : string }
    }

    emits {
      READER_ANSWERED -> internal { status : number! body : string! headers : Map string string }
      READER_TEXT { value : { data : bytes! }! }
      READER_UNREAD { error : string }
    }
  }

  page boot as ReaderStart -> Reader
}
"#;

    const KEPT: &str = r#", headers: { "orb-kept": "reads" }"#;

    /// The reader command installed in a project of its own, its answers stated kept or not, and the file it reads.
    fn reader(name: &str, headers: &str) -> (PathBuf, PathBuf, PathBuf) {
        let (cwd, store) = project(name, "cli");
        let source = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms/fake-reader.lolo");
        std::fs::write(&source, READER.replace("HEADERS", headers)).unwrap();
        let file = cwd.join("read-me.txt");
        std::fs::write(&file, "one").unwrap();
        let program = find_command_program("reader", &cwd, &store).unwrap().expect("found");
        (program, cwd, file)
    }

    fn read(program: &Path, cwd: &Path, file: &Path) -> String {
        run_command_program(program, "reader", &[file.display().to_string()], cwd).unwrap().body
    }

    #[test]
    fn an_answer_its_program_lets_be_kept_is_given_again_while_nothing_it_read_changed() {
        let (program, cwd, file) = reader("kept", KEPT);
        let first = read(&program, &cwd, &file);
        assert!(first.starts_with("one at "), "{first}");
        assert_eq!(read(&program, &cwd, &file), first, "nothing changed, so the command did not run again");
        std::fs::write(&file, "two").unwrap();
        let changed = read(&program, &cwd, &file);
        assert!(changed.starts_with("two at "), "the file it read changed: {changed}");
        assert_eq!(read(&program, &cwd, &file), changed);
    }

    #[test]
    fn a_kept_answer_is_dropped_when_its_own_program_changes() {
        let (program, cwd, file) = reader("kept-program", KEPT);
        let first = read(&program, &cwd, &file);
        assert_eq!(read(&program, &cwd, &file), first);
        std::fs::write(&program, READER.replace("HEADERS", KEPT).replace("\" at \"", "\" on \"")).unwrap();
        let changed = read(&program, &cwd, &file);
        assert!(changed.starts_with("one on "), "{changed}");
    }

    #[test]
    fn a_kept_answer_that_rests_on_a_missing_file_is_dropped_when_the_file_appears() {
        let (program, cwd, file) = reader("kept-missing", KEPT);
        std::fs::remove_file(&file).unwrap();
        let unread = read(&program, &cwd, &file);
        assert!(unread.starts_with("unread at "), "{unread}");
        assert_eq!(read(&program, &cwd, &file), unread);
        std::fs::write(&file, "here").unwrap();
        let there = read(&program, &cwd, &file);
        assert!(there.starts_with("here at "), "{there}");
    }

    /// The real `orb validate` (std-orb-validate with every rule it composes) over a program of two files: its report is
    /// kept, and dropped by a change to either file, to the rules' inputs beside it, and to nothing else.
    #[test]
    fn the_report_of_orb_validate_is_kept_until_something_it_read_changes() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let here = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let program = find_command_program("validate", &here, dir.path()).unwrap().expect("std ships orb validate");
        let part = |title: &str| format!("app part [ version: \"1.0.0\", description: \"{title}\" ]\norbital PartOrbital {{\n  entity PartRow [runtime] {{\n    id : string!\n  }}\n  trait Part -> PartRow [client] {{\n    initial: idle\n    state idle {{\n      INIT -> idle\n    }}\n  }}\n  page \"/part\" -> Part\n}}\n");
        let main = "app main [ version: \"1.0.0\", description: \"Main\" ]\norbital MainOrbital {\n  uses P from \"./part\"\n  entity MainRow [runtime] {\n    id : string!\n  }\n  trait Main = P.traits.Part { }\n  page \"/\" -> Main\n}\n";
        std::fs::write(dir.path().join("part.lolo"), part("Part")).unwrap();
        let file = dir.path().join("main.lolo");
        std::fs::write(&file, main).unwrap();
        let argv = [file.display().to_string(), "--json".to_string()];
        let slot = crate::commands::dev::AnswerSlot::of(&program, "validate", &argv, &here).unwrap();
        assert!(slot.current().is_none(), "nothing is kept before the first run");
        let first = run_command_program(&program, "validate", &argv, &here).unwrap();
        assert!(first.body.contains("\"success\"") && !first.body.contains("LOLO_PARSE_ERROR"), "a report of a program that was read: {first:?}");
        assert_eq!(slot.current().as_ref(), Some(&first), "the report is kept");
        std::fs::write(dir.path().join("unrelated.lolo"), "not a program").unwrap();
        assert_eq!(slot.current().as_ref(), Some(&first), "control: a file nobody read changes nothing");
        std::fs::write(dir.path().join("part.lolo"), part("Another part")).unwrap();
        assert!(slot.current().is_none(), "the imported file changed");
        std::fs::write(dir.path().join("part.lolo"), part("Part")).unwrap();
        assert_eq!(slot.current().as_ref(), Some(&first), "the same content again is the same input");
        std::fs::write(&file, main.replace("-> Main\n}", "-> Missing\n}")).unwrap();
        assert!(slot.current().is_none(), "the program changed");
        let broken = run_command_program(&program, "validate", &argv, &here).unwrap();
        assert!(broken.body.contains("\"valid\": false"), "the new report is the new program's: {}", broken.body);
        assert_eq!(slot.current().as_ref(), Some(&broken), "a report of findings is kept as well");
    }

    #[test]
    fn control_an_answer_its_program_does_not_let_be_kept_comes_from_a_run_each_time() {
        let (program, cwd, file) = reader("not-kept", "");
        assert_ne!(read(&program, &cwd, &file), read(&program, &cwd, &file));
    }

    #[test]
    fn control_an_answer_that_rests_on_something_no_later_check_covers_is_not_kept() {
        let (program, cwd, file) = reader("kept-unchecked", KEPT);
        let listing = READER.replace("HEADERS", KEPT).replace("(set @entity.path ", "(os/exists \"/\" { key: \"there\" emit: { success: READER_SEEN, failure: READER_SEEN } })\n        (set @entity.path ")
            .replace("    state reading {\n      INIT -> reading\n", "    state reading {\n      INIT -> reading\n      READER_SEEN -> reading\n")
            .replace("      READER_UNREAD { error : string }\n", "      READER_UNREAD { error : string }\n      READER_SEEN { }\n");
        std::fs::write(&program, listing).unwrap();
        let path = [file.display().to_string()];
        let first = run_command_program(&program, "reader", &path, &cwd).unwrap();
        assert_eq!(first.headers.get("orb-kept").map(String::as_str), Some("reads"), "the program states it: {first:?}");
        assert_ne!(first.body, read(&program, &cwd, &file), "an ask that is not a file read is not followed");
    }

    /// Steps the program in the file it is given with one `program/step` request and states the answer kept.
    const STEPPER: &str = r#"app fake-stepper [
  version: "1.0.0",
  inbound: ["cli-stepper"],
  fs: { "/**": [read] },
  description: "Steps the program in the file it is given."
]

orbital StepperOrbital {
  type StepperArgs = { argv : [string]!, cwd : string! }
  type StepperResult = { transitionFired : boolean! }
  type StepperPlayed = { trait : string!, result : StepperResult! }

  entity StepperRun [runtime] {
    id : string!
    path : string = ""
  }

  trait Stepper -> StepperRun {
    initial: ready

    state ready {
      INIT -> ready
      STEPPER_CALLED -> reading
        (set @entity.path (default (array/first (object/get (json/parse @payload.rawBody StepperArgs) "argv")) ""))
        (os/read-file (default (array/first (object/get (json/parse @payload.rawBody StepperArgs) "argv")) "") { key: "text" emit: { success: STEPPER_TEXT, failure: STEPPER_FAILED } })
    }

    state reading {
      INIT -> reading
      STEPPER_TEXT -> reading
        (program/read (default (bytes/to-string @payload.value.data) "") { key: "program" emit: { success: STEPPER_PROGRAM, failure: STEPPER_FAILED } })
      STEPPER_PROGRAM -> reading
        (program/step @payload.value [REQUEST] { key: "steps" emit: { success: STEPPER_STEPPED, failure: STEPPER_FAILED } source: @entity.path OPTIONS })
      STEPPER_STEPPED -> ready
        (emit STEPPER_ANSWERED { status: 200, body: (json/stringify @payload.value), headers: { "orb-kept": "reads" } })
      STEPPER_FAILED -> ready
        (emit STEPPER_ANSWERED { status: 500, body: (default @payload.error "") })
    }

    listens {
      STEPPER_CALLED -> inbound "cli-stepper" answers STEPPER_ANSWERED {
        headers : Map string string
        rawBody : string!
      }
      STEPPER_TEXT { value : { data : bytes! }! }
      STEPPER_PROGRAM { value : SExpr! }
      STEPPER_STEPPED { value : [StepperPlayed]! }
      STEPPER_FAILED { error : string }
    }

    emits {
      STEPPER_ANSWERED -> internal { status : number! body : string! headers : Map string string }
      STEPPER_TEXT { value : { data : bytes! }! }
      STEPPER_PROGRAM { value : SExpr! }
      STEPPER_STEPPED { value : [StepperPlayed]! }
      STEPPER_FAILED { error : string }
    }
  }

  page boot as StepperStart -> Stepper
}
"#;

    const STEPPED: &str = r#"app stepped [
  version: "1.0.0",
  description: "The program stepped."
]

orbital O {
  entity E [runtime] {
    id : string!
    text : string = ""
    n : number = 0
  }

  trait T -> E {
    initial: idle

    state idle {
      ARMS
    }
  }

  page "/" -> T
}
"#;

    const STEPPED_ROW: &str = r#"app stepped [
  version: "1.0.0",
  description: "Makes one row."
]

orbital O {
  entity Row [persistent: rows] {
    @create (= 1 1)
    @read (= 1 1)
    id : string!
    text : string = ""
  }

  trait T -> Row {
    initial: idle

    state idle {
      ARMS
    }
  }

  page "/" -> T
}
"#;

    /// A step at a stated time, as `orb goldens` plays every one.
    const PLAIN: &str = r#"{ orbital: "O", trait: "T", from: "idle", event: "INIT", payload: {}, now: 1800000000000 }"#;
    const NO_TIME: &str = r#"{ orbital: "O", trait: "T", from: "idle", event: "INIT", payload: {} }"#;

    fn arms(source: &str, effect: &str) -> String {
        source.replace("ARMS", &format!("INIT -> idle\n        {effect}"))
    }

    /// The stepper command installed in a project of its own, and the file holding the program it steps.
    fn stepper(name: &str, stepped: &str, request: &str, options: &str) -> (PathBuf, PathBuf, PathBuf) {
        let (cwd, store) = project(name, "cli");
        let source = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms/fake-stepper.lolo");
        std::fs::write(&source, STEPPER.replace("REQUEST", request).replace("OPTIONS", options)).unwrap();
        let file = cwd.join("stepped.lolo");
        std::fs::write(&file, stepped).unwrap();
        let program = find_command_program("stepper", &cwd, &store).unwrap().expect("found");
        (program, cwd, file)
    }

    fn stepper_slot(program: &Path, cwd: &Path, file: &Path) -> crate::commands::dev::AnswerSlot {
        crate::commands::dev::AnswerSlot::of(program, "stepper", &[file.display().to_string()], cwd).unwrap()
    }

    /// Runs the stepper, whose step fires and whose program states it kept; `true` once the store holds its answer. Facts of
    /// the machine are counted for the whole process, so a test beside this one can hold an answer back: it is asked again.
    fn run_stepper((program, cwd, file): &(PathBuf, PathBuf, PathBuf)) -> bool {
        let slot = stepper_slot(program, cwd, file);
        (0..20).any(|_| {
            let answer = run_command_program(program, "stepper", &[file.display().to_string()], cwd).unwrap();
            assert!(answer.body.contains("\"transitionFired\":true"), "the step ran and fired: {answer:?}");
            assert_eq!(answer.headers.get("orb-kept").map(String::as_str), Some("reads"), "{answer:?}");
            slot.current().inspect(|kept| assert_eq!(kept, &answer)).is_some()
        })
    }

    #[test]
    fn a_step_that_reads_no_clock_and_draws_nothing_is_answered_from_the_store() {
        let at = stepper("step-pure", &arms(STEPPED, "(set @entity.text \"on\")"), PLAIN, "");
        assert!(run_stepper(&at), "the step's reads are the record");
        let (program, cwd, file) = &at;
        let held = stepper_slot(program, cwd, file).current().expect("kept");
        assert_eq!(run_command_program(program, "stepper", &[file.display().to_string()], cwd).unwrap(), held);
        std::fs::write(file, arms(STEPPED, "(set @entity.text \"off\")")).unwrap();
        assert!(stepper_slot(program, cwd, file).current().is_none(), "control: the stepped program changed");
    }

    #[test]
    fn a_step_is_kept_only_when_its_time_is_stated() {
        let effect = arms(STEPPED, "(set @entity.text (str/concat \"\" @now \" \" (time/now)))");
        assert!(run_stepper(&stepper("step-now-stated", &effect, PLAIN, "")), "a stated time is repeatable");
        assert!(!run_stepper(&stepper("step-now-unstated", &effect, NO_TIME, "")), "control: the machine's clock was read");
    }

    #[test]
    fn a_step_that_writes_a_time_in_the_machines_zone_is_never_kept() {
        let zone = |zone: &str| arms(STEPPED, &format!("(set @entity.text (time/format @now \"HH:mm\" \"{zone}\"))"));
        assert!(run_stepper(&stepper("step-utc", &zone("UTC"), PLAIN, "")), "control: a stated zone is repeatable");
        assert!(!run_stepper(&stepper("step-local", &zone("local"), PLAIN, "")));
    }

    #[test]
    fn a_step_that_draws_without_a_seed_is_never_kept_and_a_seeded_draw_is() {
        let seeded = arms(STEPPED, "(prob/seed 42)\n        (set @entity.n (prob/uniform 0 1))");
        assert!(run_stepper(&stepper("step-seeded", &seeded, PLAIN, "")), "a seeded draw repeats");
        let drawn = arms(STEPPED, "(set @entity.n (prob/uniform 0 1))");
        assert!(!run_stepper(&stepper("step-drawn", &drawn, PLAIN, "")), "control: the stream came from the host");
        assert!(!run_stepper(&stepper("step-drawn-at", &drawn, PLAIN, "")), "edge: a stated time does not fix a draw");
    }

    #[test]
    fn a_step_that_creates_a_row_is_kept_as_memory_counts_its_ids() {
        let stated = arms(STEPPED_ROW, "(persist create Row { id: \"r1\", text: \"x\" })");
        assert!(run_stepper(&stepper("step-stated-id", &stated, PLAIN, ", store: \"memory\"")), "nothing was drawn");
        let minted = arms(STEPPED_ROW, "(persist create Row { text: \"x\" })");
        assert!(run_stepper(&stepper("step-minted-id", &minted, PLAIN, ", store: \"memory\"")), "the id is the same in every run");
    }

    #[test]
    fn a_live_or_costed_step_is_never_kept() {
        let pure = arms(STEPPED, "(set @entity.text \"on\")");
        assert!(run_stepper(&stepper("step-replay", &pure, PLAIN, ", live: false, cost: false")), "control: the plain replay");
        assert!(!run_stepper(&stepper("step-live", &pure, PLAIN, ", live: true")), "a live run asks the machine");
        assert!(!run_stepper(&stepper("step-cost", &pure, PLAIN, ", cost: true")), "a cost is measured, not repeated");
    }

    #[test]
    fn a_kept_step_is_dropped_by_a_change_to_a_file_its_program_imports() {
        let part = |title: &str| format!("app part [ version: \"1.0.0\", description: \"{title}\" ]\norbital PartOrbital {{\n  entity PartRow [runtime] {{\n    id : string!\n  }}\n  trait Part -> PartRow [client] {{\n    initial: idle\n    state idle {{\n      INIT -> idle\n    }}\n  }}\n  page \"/part\" -> Part\n}}\n");
        let main = "app main [ version: \"1.0.0\", description: \"Main\" ]\norbital MainOrbital {\n  uses P from \"./part\"\n  entity MainRow [runtime] {\n    id : string!\n  }\n  trait Main = P.traits.Part { }\n  page \"/\" -> Main\n}\n";
        let request = r#"{ orbital: "MainOrbital", trait: "Main", from: "idle", event: "INIT", payload: {}, now: 1800000000000 }"#;
        let at = stepper("step-import", main, request, "");
        let (program, cwd, file) = &at;
        std::fs::write(cwd.join("part.lolo"), part("Part")).unwrap();
        std::fs::write(file, main.replace("./part", &cwd.join("part").display().to_string())).unwrap();
        assert!(run_stepper(&at));
        std::fs::write(cwd.join("unrelated.lolo"), "not a program").unwrap();
        assert!(stepper_slot(program, cwd, file).current().is_some(), "control: a file nobody read");
        std::fs::write(cwd.join("part.lolo"), part("Another part")).unwrap();
        assert!(stepper_slot(program, cwd, file).current().is_none(), "the imported file changed");
    }

    #[test]
    fn a_kept_step_is_dropped_by_a_change_to_the_programs_catalog() {
        let spoken = arms(STEPPED, "(render-ui main { type: \"typography\", content: (i18n/t \"greeting\") })")
            .replace("version: \"1.0.0\",", "version: \"1.0.0\",\n  locales: [en],");
        let at = stepper("step-catalog", &spoken, PLAIN, "");
        let (program, cwd, file) = &at;
        std::fs::create_dir_all(cwd.join("locales/en")).unwrap();
        std::fs::write(cwd.join("locales/en/stepped.json"), r#"{"greeting":"Hello"}"#).unwrap();
        assert!(run_stepper(&at));
        std::fs::write(cwd.join("locales/en/other.json"), "{}").unwrap();
        assert!(stepper_slot(program, cwd, file).current().is_some(), "control: another program's catalog");
        std::fs::write(cwd.join("locales/en/stepped.json"), r#"{"greeting":"Hi"}"#).unwrap();
        assert!(stepper_slot(program, cwd, file).current().is_none(), "the catalog changed");
    }

    fn written(answer: &CommandAnswer) -> (String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        answer.write_to(&mut out, &mut err).unwrap();
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn an_answer_stderr_reaches_stderr_and_its_status_is_the_exit_code() {
        let (cwd, store) = project("stderr", "cli");
        with_stderr_program(&cwd);
        let program = find_command_program("warn", &cwd, &store)
            .unwrap()
            .expect("the stderr program is found");
        let refused = run_command_program(&program, "warn", &[], &cwd).unwrap();
        assert_eq!(
            refused,
            CommandAnswer {
                code: 2,
                body: String::new(),
                stderr: Some("usage: orb warn <words>".into()),
                headers: Default::default()
            }
        );
        assert_eq!(
            written(&refused),
            (String::new(), "usage: orb warn <words>\n".into())
        );
        let answered = run_command_program(&program, "warn", &["hi".into()], &cwd).unwrap();
        assert_eq!(
            answered,
            CommandAnswer {
                code: 0,
                body: "hi".into(),
                stderr: None,
                headers: Default::default()
            },
            "an answer that omits stderr has none"
        );
        assert_eq!(written(&answered), ("hi\n".into(), String::new()));
    }

    #[test]
    fn control_an_answer_without_stderr_prints_its_body_on_stdout_only() {
        let (cwd, store) = project("no-stderr", "cli");
        let program = find_command_program("echo", &cwd, &store)
            .unwrap()
            .expect("the cli program is found");
        let refused = run_command_program(&program, "echo", &[], &cwd).unwrap();
        assert_eq!(
            refused,
            CommandAnswer {
                code: 2,
                body: "usage: orb echo <words>".into(),
                stderr: None,
                headers: Default::default()
            }
        );
        assert_eq!(
            written(&refused),
            ("usage: orb echo <words>\n".into(), String::new())
        );
    }

    #[test]
    fn a_program_that_fails_to_lower_fails_only_its_own_command() {
        let (cwd, store) = project("lower-broken", "cli");
        let dir = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms");
        std::fs::write(
            dir.join("fake-bad.lolo"),
            ECHO.replace("cli-echo", "cli-bad")
                .replace("status : number!", "status : Nope!"),
        )
        .unwrap();
        let echo = find_command_program("echo", &cwd, &store)
            .unwrap()
            .expect("the healthy command still resolves");
        let CommandAnswer {
            code, body: out, ..
        } = run_command_program(&echo, "echo", &["hi".into()], &cwd).unwrap();
        assert_eq!((code, out.as_str()), (0, "hi"));
        let bad = find_command_program("bad", &cwd, &store)
            .unwrap()
            .expect("the broken program's hook is still readable");
        assert!(
            bad.ends_with("cli/atoms/fake-bad.lolo"),
            "{}",
            bad.display()
        );
        let error = run_command_program(&bad, "bad", &[], &cwd)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("fake-bad.lolo") && error.contains("Nope"),
            "{error}"
        );
        assert_eq!(
            find_command_program("nope", &cwd, &store).unwrap(),
            None,
            "control: a lowering failure is not a missing command"
        );
    }

    #[test]
    fn an_unparseable_program_is_reported_only_where_no_healthy_program_answers() {
        let (cwd, store) = project("parse-broken", "cli");
        with_broken_program(&cwd);
        let echo = find_command_program("echo", &cwd, &store)
            .unwrap()
            .expect("the healthy command still resolves");
        assert!(
            echo.ends_with("cli/atoms/fake-echo.lolo"),
            "{}",
            echo.display()
        );
        assert_eq!(
            routed(&["echo", "hi"], &cwd, &store),
            Some(("echo".into(), words(&["hi"])))
        );
        let error = find_command_program("nope", &cwd, &store)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("fake-broken.lolo") && error.contains("`cli-nope`"),
            "{error}"
        );
    }

    fn with_programs(cwd: &Path, hooks: &[&str]) {
        let dir = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms");
        for hook in hooks {
            std::fs::write(
                dir.join(format!("fake-{hook}.lolo")),
                ECHO.replace("cli-echo", hook),
            )
            .unwrap();
        }
    }

    fn with_broken_program(cwd: &Path) {
        let dir = cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms");
        std::fs::write(
            dir.join("fake-broken.lolo"),
            "app fake-broken [ this does not parse",
        )
        .unwrap();
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    fn routed(args: &[&str], cwd: &Path, store: &Path) -> Option<(String, Vec<String>)> {
        resolve_program_command(&words(args), cwd, store)
            .unwrap()
            .map(|c| (c.command, c.argv))
    }

    #[test]
    fn program_first_a_word_resolves_to_the_program_declaring_it() {
        let (cwd, store) = project("program-first", "cli");
        with_programs(
            &cwd,
            &["cli-run2", "cli-behaviors", "cli-behaviors-describe"],
        );
        assert_eq!(
            routed(&["run2", "a"], &cwd, &store),
            Some(("run2".into(), words(&["a"])))
        );
        assert_eq!(
            routed(&["behaviors", "describe", "x"], &cwd, &store),
            Some(("behaviors-describe".into(), words(&["x"]))),
            "the two-word hook is tried first"
        );
        assert_eq!(
            routed(&["behaviors", "catalog"], &cwd, &store),
            Some(("behaviors".into(), words(&["catalog"])))
        );
        let command =
            resolve_program_command(&words(&["behaviors", "describe", "hi"]), &cwd, &store)
                .unwrap()
                .unwrap();
        let CommandAnswer {
            code, body: out, ..
        } = run_command_program(&command.program, &command.command, &command.argv, &cwd).unwrap();
        assert_eq!((code, out.as_str()), (0, "hi"));
    }

    #[test]
    #[ignore = "lands with G-ORB-487 (absolute-path ruling)"]
    fn the_longest_declared_hook_is_tried_first_whatever_its_word_count() {
        let (cwd, store) = project("longest-first", "cli");
        with_programs(
            &cwd,
            &["cli-behaviors", "cli-behaviors-vectors", "cli-behaviors-vectors-snapshot"],
        );
        assert_eq!(
            routed(&["behaviors", "vectors", "snapshot", "out"], &cwd, &store),
            Some(("behaviors-vectors-snapshot".into(), words(&["out"])))
        );
        assert_eq!(
            routed(&["behaviors", "vectors", "check"], &cwd, &store),
            Some(("behaviors-vectors".into(), words(&["check"]))),
            "control: the next shorter hook answers when the longest is not declared"
        );
        assert_eq!(
            routed(&["behaviors", "catalog"], &cwd, &store),
            Some(("behaviors".into(), words(&["catalog"])))
        );
        assert_eq!(
            routed(&["behaviors", "vectors", "snapshot", "--json"], &cwd, &store),
            Some(("behaviors-vectors-snapshot".into(), words(&["--json"]))),
            "a flag ends the words and stays argv"
        );
        assert_eq!(
            routed(&["behaviors", "--json", "vectors"], &cwd, &store),
            Some(("behaviors".into(), words(&["--json", "vectors"]))),
            "control: words after a flag are argv, never part of the hook"
        );
    }

    #[test]
    #[ignore = "lands with G-ORB-487 (absolute-path ruling)"]
    fn command_candidates_run_from_all_leading_words_down_to_one() {
        let args = words(&["a", "b", "c", "--x", "d"]);
        let found: Vec<(String, Vec<String>)> = command_candidates(&args)
            .into_iter()
            .map(|(hook, rest)| (hook, rest.to_vec()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("a-b-c".to_string(), words(&["--x", "d"])),
                ("a-b".to_string(), words(&["c", "--x", "d"])),
                ("a".to_string(), words(&["b", "c", "--x", "d"])),
            ]
        );
        assert!(command_candidates(&words(&["--x", "a"])).is_empty());
    }

    #[test]
    fn simulate_and_language_which_resolve_to_their_programs_and_clap_no_longer_has_them() {
        use clap::Parser;
        let (cwd, store) = project("route1", "cli");
        with_programs(&cwd, &["cli-simulate", "cli-language"]);
        assert_eq!(
            routed(&["simulate", "app.lolo"], &cwd, &store),
            Some(("simulate".into(), words(&["app.lolo"])))
        );
        assert_eq!(
            routed(&["language", "which"], &cwd, &store),
            Some(("language".into(), words(&["which"])))
        );
        assert!(crate::Cli::try_parse_from(["orb", "validate", "a.lolo", "--simulate"]).is_err());
        assert!(crate::Cli::try_parse_from(["orb", "language", "which"]).is_err());
    }

    #[test]
    fn a_bare_orb_runs_the_program_declaring_the_launchpad_hook() {
        let (cwd, store) = project("bare-launchpad", "cli");
        with_programs(&cwd, &["cli-launchpad"]);
        assert_eq!(routed(&[], &cwd, &store), Some(("launchpad".to_string(), Vec::new())));
        assert_eq!(routed(&["launchpad"], &cwd, &store), Some(("launchpad".to_string(), Vec::new())), "control: the word names it too");
        assert_eq!(routed(&["--help"], &cwd, &store), None, "control: a flag alone still reaches clap");
    }

    #[test]
    fn control_a_word_with_no_program_reaches_clap() {
        let (cwd, store) = project("no-program", "cli");
        assert_eq!(routed(&["validate", "app.lolo"], &cwd, &store), None);
        assert_eq!(routed(&["behaviors", "catalog"], &cwd, &store), None);
        assert_eq!(routed(&["--help"], &cwd, &store), None);
        assert_eq!(
            routed(&["--list"], &cwd, &store),
            None,
            "a leading flag names no program"
        );
        assert_eq!(routed(&[], &cwd, &store), None);
    }

    #[test]
    fn the_agent_words_are_not_clap_subcommands() {
        use clap::Parser;
        for args in [
            &["orb", "fix", "a.orb"][..],
            &["orb", "login"],
            &["orb", "eval", "--all"],
            &["orb", "trace"],
            &["orb", "--list"],
        ] {
            let error = crate::Cli::try_parse_from(args)
                .err()
                .unwrap_or_else(|| panic!("{args:?} parsed"));
            assert!(
                matches!(
                    error.kind(),
                    clap::error::ErrorKind::InvalidSubcommand
                        | clap::error::ErrorKind::UnknownArgument
                ),
                "{args:?}: {:?}",
                error.kind()
            );
        }
    }

    #[test]
    fn a_word_no_program_declares_and_clap_lacks_is_a_named_not_installed_error() {
        let message = not_installed(&words(&["validate", "a.lolo"])).expect("refused");
        assert!(
            message.starts_with("ORB_COMMAND_NOT_INSTALLED")
                && message.contains("`cli-validate`")
                && message.contains("orb update"),
            "{message}"
        );
        assert_eq!(
            not_installed(&words(&["run", "a.lolo"])),
            None,
            "control: a bootloader command reaches clap"
        );
        assert_eq!(
            not_installed(&words(&["--version"])),
            None,
            "control: a flag reaches clap"
        );
        assert_eq!(
            not_installed(&[]),
            None,
            "control: no words prints the help"
        );
    }

    #[test]
    fn g_cross_415_a_word_that_prefixes_declared_hooks_is_a_group_that_lists_its_subcommands() {
        let programs = CliPrograms {
            declared: vec![(
                PathBuf::from("std-orb-behaviors.lolo"),
                vec!["cli-behaviors-describe".to_string(), "cli-behaviors-catalog".to_string(), "cli-validate".to_string()],
            )],
            unusable: Vec::new(),
        };
        let refusal = programs.group_refusal("behaviors").expect("a group");
        assert!(refusal.contains("catalog, describe"), "{refusal}");
        assert!(!refusal.contains("ORB_COMMAND_NOT_INSTALLED"), "{refusal}");
        assert_eq!(programs.group_refusal("validate"), None, "control: a plain command is no group");
        assert_eq!(programs.group_refusal("nothing"), None, "control: an undeclared word is no group");
    }

    #[test]
    fn control_a_kept_subcommand_still_parses() {
        use clap::Parser;
        assert!(crate::Cli::try_parse_from(["orb", "run", "app.lolo"]).is_ok());
        assert!(crate::Cli::try_parse_from(["orb"]).is_ok());
    }

    #[test]
    fn every_reserved_word_is_a_clap_subcommand_or_flag() {
        use clap::CommandFactory;
        let clap = crate::Cli::command();
        for word in RESERVED_COMMANDS
            .iter()
            .filter(|w| !w.starts_with('-') && **w != "help")
        {
            assert!(
                clap.find_subcommand(word).is_some(),
                "`{word}` is reserved but clap has no such subcommand"
            );
        }
    }

    #[test]
    fn a_reserved_word_reaches_clap_even_with_a_broken_cli_program() {
        let (cwd, store) = project("reserved-broken", "cli");
        with_broken_program(&cwd);
        let lines: [&[&str]; 2] = [
            &["--version"],
            &["--help"],
        ];
        for args in lines {
            assert_eq!(
                resolve_program_command(&words(args), &cwd, &store)
                    .unwrap()
                    .map(|c| c.command),
                None,
                "{args:?}"
            );
        }
    }

    #[test]
    fn control_a_non_reserved_word_with_a_broken_cli_program_surfaces_the_error() {
        let (cwd, store) = project("nonreserved-broken", "cli");
        with_broken_program(&cwd);
        let error = resolve_program_command(&words(&["fix"]), &cwd, &store)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fake-broken.lolo"), "{error}");
    }

    #[test]
    fn a_program_declaring_a_reserved_word_is_refused() {
        let (cwd, store) = project("reserved-declared", "cli");
        with_programs(&cwd, &["cli-run"]);
        assert_eq!(
            routed(&["echo", "hi"], &cwd, &store),
            Some(("echo".into(), words(&["hi"]))),
            "other commands still resolve"
        );
        let error = resolve_program_command(&words(&["nope"]), &cwd, &store)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`cli-run`") && error.contains("`run` is a reserved"),
            "{error}"
        );
        assert_eq!(
            routed(&["run"], &cwd, &store),
            None,
            "the reserved word itself still reaches clap"
        );
    }

    #[test]
    fn each_package_word_reaches_the_packages_program_with_its_word_in_argv() {
        let (cwd, store) = project("package-words", "cli");
        with_broken_program(&cwd);
        std::fs::remove_file(cwd.join("node_modules/@fake/cli/behaviors/lolo/cli/atoms/fake-broken.lolo")).unwrap();
        with_programs(&cwd, &["cli-packages"]);
        for (args, argv) in [
            (&["update"][..], &["update"][..]),
            (&["add", "@x/y"], &["add", "@x/y"]),
            (&["remove", "@x/y"], &["remove", "@x/y"]),
            (&["list", "--json"], &["list", "--json"]),
        ] {
            assert_eq!(routed(args, &cwd, &store), Some(("packages".into(), words(argv))), "{args:?}");
        }
        assert_eq!(routed(&["lists"], &cwd, &store), None, "control: a lookalike word is not a package word");
    }

    #[test]
    fn a_hook_under_a_reserved_word_is_reserved_and_a_lookalike_is_not() {
        assert_eq!(reserved_word_of("cli-run"), Some("run"));
        assert_eq!(
            reserved_word_of("cli-validate"),
            None,
            "validate is a std program now"
        );
        assert_eq!(reserved_word_of("cli-run-foo"), Some("run"));
        assert_eq!(reserved_word_of("cli-runner"), None);
        assert_eq!(reserved_word_of("cli-status"), None);
        assert_eq!(reserved_word_of("run"), None);
    }

    const LISTENER: &str = r#"app fake-listener [
  version: "1.0.0",
  net: { "127.0.0.1:0": [listen] },
  description: "Listens on a free local port and moves to serving once it accepts a connection."
]

orbital ListenerOrbital {
  entity Listener [runtime] {
    id : string!
  }

  trait Listen -> Listener {
    initial: booting

    state booting {
      INIT -> booting
        (os/tcp-listen "127.0.0.1" 0 { key: "listener" emit: { success: LISTENING failure: LISTEN_FAILED onMessage: ACCEPTED } })
      LISTENING -> listening
        (emit BOUND { port: @payload.value.port })
      LISTEN_FAILED -> booting
    }

    state listening {
      INIT -> listening
      ACCEPTED -> serving
    }

    state serving {
      INIT -> serving
      ACCEPTED -> serving
    }

    emits {
      LISTENING { value : { sock : number  address : string  port : number }!  key : string }
      LISTEN_FAILED { error : string kind : string }
      ACCEPTED { value : { sock : number!  peer : string! }!  key : string }
      BOUND -> external { port : number! }
    }
  }

  page boot as ListenerStart -> Listen
}
"#;

    fn run_fixture(name: &str, source: &str) -> PathBuf {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| {
            crate::lower_lolo_file(path, loader.reads())
        });
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("orb-run-{name}-{}-{call}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.lolo"));
        std::fs::write(&path, source).unwrap();
        path
    }

    fn bound_port(runtime: &orbital_shell_rust::host::Host) -> u16 {
        let emits: Vec<_> = runtime
            .trace()
            .into_iter()
            .flat_map(|t| t.outcomes)
            .flat_map(|o| o.emits)
            .collect();
        let bound = emits
            .iter()
            .find(|e| e.event == "BOUND")
            .unwrap_or_else(|| panic!("no BOUND emit in {emits:?}"));
        bound.payload["port"]
            .as_f64()
            .filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p))
            .map(|p| p as u16)
            .expect("a port")
    }

    #[test]
    fn run_holds_a_listening_program_open_until_stopped() {
        bounded(run_holds_a_listening_program_body);
    }

    /// Run `body` on a thread of its own and fail if it has not finished within 30 s, so a blocked listener, accept or
    /// lock fails the test instead of hanging the binary.
    fn bounded(body: fn()) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(body);
            let _ = done.send(outcome.is_ok());
        });
        match finished.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(true) => {}
            Ok(false) => panic!("the bounded body failed (its panic is printed above)"),
            Err(_) => panic!("the bounded body did not finish within 30 s"),
        }
    }

    fn run_holds_a_listening_program_body() {
        let program = run_fixture("listener", LISTENER);
        let runtime = boot_run(&program, true).unwrap();
        assert_eq!(
            runtime.open_calls().iter().map(|key| orbital_core::runtime::resumable::program_call_key(key)).collect::<Vec<_>>(),
            vec!["listener"],
            "{}",
            serde_json::to_string(&runtime.trace()).unwrap()
        );
        let port = bound_port(&runtime);
        let stop = orbital_shell_rust::host::run::Stop::default();
        let held = std::thread::spawn({
            let runtime = runtime.clone();
            let stop = stop.clone();
            move || hold(&runtime, &stop)
        });
        let _conn =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("the listener accepts");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runtime
            .get_state(None, "Listen", RUN_ENTITY)
            .map(|s| s.current_state)
            != Some("serving".to_string())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the accepted connection reached the program"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!held.is_finished(), "an open listener keeps the run alive");
        stop.stop();
        assert_eq!(held.join().unwrap(), RunEnd::Stopped);
        assert!(
            runtime.open_calls().is_empty(),
            "stopping cancels the open stream"
        );
    }

    /// P-058 step 11 W13: a stop set to come after a while ends a held listener at that instant, from the hold's own sleep,
    /// with no thread of the host's sleeping to stop it (`settleMs`).
    #[test]
    fn run_holds_a_listening_program_until_its_stop_comes_by_itself() {
        bounded(run_until_stop_comes_body);
    }

    fn run_until_stop_comes_body() {
        let program = run_fixture("listener", LISTENER);
        let runtime = boot_run(&program, true).unwrap();
        let started = std::time::Instant::now();
        let stop = orbital_shell_rust::host::run::Stop::after(std::time::Duration::from_millis(200));
        assert_eq!(hold(&runtime, &stop), RunEnd::Stopped);
        assert!(started.elapsed() >= std::time::Duration::from_millis(200), "the hold ended before its stop came");
        assert!(runtime.open_calls().is_empty(), "the stop cancels the open stream");
    }

    #[test]
    fn control_run_of_a_program_with_no_stream_ends_after_init() {
        bounded(control_run_body);
    }

    fn control_run_body() {
        let program = run_fixture("idle", ECHO);
        let runtime = boot_run(&program, false).unwrap();
        assert_eq!(hold(&runtime, &orbital_shell_rust::host::run::Stop::default()), RunEnd::Idle);
    }

    /// `relay: false` is G-ORB-472: `SplitCli` handles `cli-split` while only `SplitEngine` emits its answer.
    fn split_program(relay: bool) -> String {
        let relay_arm = if relay {
            "\n      RELAYED -> ready\n        (emit SPLIT_ANSWERED { status: @payload.status, body: @payload.body })"
        } else {
            ""
        };
        let relay_listen = if relay {
            "\n      SplitEngine.SPLIT_ANSWERED -> RELAYED\n      RELAYED { status : number!  body : string! }"
        } else {
            ""
        };
        format!(
            r#"app fake-split [
  version: "1.0.0",
  inbound: ["cli-split"],
  description: "Hands its call to an engine trait that answers."
]

orbital SplitOrbital {{
  entity SplitRun [runtime] {{
    id : string!
  }}

  trait SplitCli -> SplitRun {{
    initial: ready

    state ready {{
      INIT -> ready
      SPLIT_CALLED -> ready
        (emit SPLIT_START {{}}){relay_arm}
    }}

    emits {{
      SPLIT_ANSWERED -> internal {{ status : number! body : string! }}
      SPLIT_START -> external {{}}
    }}

    listens {{
      SPLIT_CALLED -> inbound "cli-split" answers SPLIT_ANSWERED {{
        headers : Map string string
        rawBody : string
      }}{relay_listen}
    }}
  }}

  trait SplitEngine -> SplitRun {{
    initial: ready

    state ready {{
      INIT -> ready
      STARTED -> ready
        (emit SPLIT_ANSWERED {{ status: 200, body: "engine done" }})
    }}

    emits {{
      SPLIT_ANSWERED -> external {{ status : number! body : string! }}
    }}

    listens {{
      SplitCli.SPLIT_START -> STARTED
      STARTED {{}}
    }}
  }}

  page boot as SplitStart -> SplitCli, SplitEngine
}}
"#
        )
    }

    #[test]
    fn a_command_whose_answer_only_a_sibling_trait_emits_answers_unanswered_instead_of_hanging() {
        bounded(|| {
            let program = run_fixture("split", &split_program(false));
            let CommandAnswer {
                code, body: out, ..
            } = run_command_program(&program, "split", &[], Path::new(".")).unwrap();
            assert_eq!(code, 1, "{out}");
            let body: serde_json::Value =
                orbital_core::json_value::from_json_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
            assert_eq!(
                (
                    body["code"].as_str(),
                    body["trait"].as_str(),
                    body["event"].as_str()
                ),
                (
                    Some("inbound-unanswered"),
                    Some("SplitCli"),
                    Some("SPLIT_CALLED")
                )
            );
        });
    }

    #[test]
    fn a_command_whose_sibling_trait_effect_fails_answers_unanswered_naming_that_failure() {
        bounded(|| {
            let failing = split_program(false)
                .replace("id : string!\n  }", "id : string!\n    n : number = 0\n  }")
                .replace(
                    "      STARTED -> ready\n",
                    "      STARTED -> ready\n        (set @entity.n (time/diff \"not a date\" \"nor this\"))\n",
                );
            let program = run_fixture("split-fail", &failing);
            let CommandAnswer { code, body: out, .. } =
                run_command_program(&program, "split", &[], Path::new(".")).unwrap();
            assert_eq!(code, 1, "{out}");
            let body: serde_json::Value = orbital_core::json_value::from_json_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
            assert_eq!(body["code"].as_str(), Some("inbound-unanswered"), "{out}");
            let failures = body["failures"].as_array().unwrap_or_else(|| panic!("no failures: {out}"));
            assert!(failures.iter().any(|f| f.as_str().is_some_and(|f| f.starts_with("SplitEngine:"))), "{out}");
            let quiet = run_fixture("split-fail-control", &split_program(false));
            let CommandAnswer { body: control, .. } =
                run_command_program(&quiet, "split", &[], Path::new(".")).unwrap();
            assert!(!control.contains("failures"), "control: a clean cascade names no failure: {control}");
        });
    }

    #[test]
    fn control_a_command_that_relays_its_engines_answer_answers_it() {
        bounded(|| {
            let program = run_fixture("split-relay", &split_program(true));
            let CommandAnswer {
                code, body: out, ..
            } = run_command_program(&program, "split", &[], Path::new(".")).unwrap();
            assert_eq!((code, out.as_str()), (0, "engine done"));
        });
    }

    /// G-STD-249: `entry` is what `TICK_CALLED` does. `waits` moves to `waiting`, where a `[background]` tick
    /// answers; `waits_then_cancels` moves there and leaves again in the same dispatch; `stays` never waits.
    fn tick_program(entry: &str) -> String {
        let (arm, cancel_arm) = match entry {
            "waits" => ("-> waiting", ""),
            "waits_then_cancels" => ("-> waiting\n        (emit CANCEL {})", "\n      CANCEL -> ready"),
            _ => ("-> ready", ""),
        };
        format!(
            r#"app fake-tick [
  version: "1.0.0",
  inbound: ["cli-tick"],
  description: "Answers on the first background tick after its call."
]

orbital TickOrbital {{
  entity TickRun [runtime] {{
    id : string!
  }}

  trait TickCli -> TickRun {{
    initial: ready

    state ready {{
      INIT -> ready
      TICK_CALLED {arm}
    }}

    state waiting {{
      INIT -> ready
      BEAT -> ready
        (emit TICK_ANSWERED {{ status: 200, body: "late" }}){cancel_arm}
    }}

    ticks {{
      beat every 50ms in waiting [background]
        (emit BEAT {{}})
    }}

    listens {{
      TICK_CALLED -> inbound "cli-tick" answers TICK_ANSWERED {{
        headers : Map string string
        rawBody : string
      }}
    }}

    emits {{
      TICK_ANSWERED -> internal {{ status : number! body : string! }}
      BEAT -> internal {{}}
      CANCEL -> internal {{}}
    }}
  }}

  page boot as TickStart -> TickCli
}}
"#
        )
    }

    fn run_tick_program(name: &str, entry: &str) -> (CommandAnswer, std::time::Duration) {
        let program = run_fixture(name, &tick_program(entry));
        let started = std::time::Instant::now();
        let answer = run_command_program(&program, "tick", &[], Path::new(".")).unwrap();
        (answer, started.elapsed())
    }

    #[test]
    fn g_std_249_a_command_waiting_on_its_own_background_tick_is_answered_not_unanswered() {
        bounded(|| {
            let (CommandAnswer { code, body, .. }, _) = run_tick_program("tick-waits", "waits");
            assert_eq!((code, body.as_str()), (0, "late"), "{body}");
        });
    }

    #[test]
    fn g_std_249_control_a_command_with_no_pending_tick_ends_at_once() {
        bounded(|| {
            let (CommandAnswer { code, body, .. }, took) = run_tick_program("tick-stays", "stays");
            assert_eq!(code, 1, "{body}");
            assert!(body.contains("inbound-unanswered"), "{body}");
            assert!(took < std::time::Duration::from_secs(5), "a program with no pending timer must not hold the request: {took:?}");
        });
    }

    #[test]
    fn g_std_249_edge_a_tick_cancelled_before_it_fires_does_not_hold_the_request_open() {
        bounded(|| {
            let (CommandAnswer { code, body, .. }, took) = run_tick_program("tick-cancels", "waits_then_cancels");
            assert_eq!(code, 1, "{body}");
            assert!(body.contains("inbound-unanswered"), "{body}");
            assert!(took < std::time::Duration::from_secs(5), "a cancelled timer must not hold the request: {took:?}");
        });
    }

    #[test]
    fn control_the_same_hook_outside_the_cli_topic_is_not_a_command() {
        let (cwd, store) = project("other-topic", "infra");
        assert_eq!(find_command_program("echo", &cwd, &store).unwrap(), None);
    }

    #[test]
    fn a_package_change_asks_the_notice_to_record_and_any_other_command_asks_nothing() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for changed in [&["update", "--global"][..], &["add", "@x/y@1.0.0"], &["remove", "@x/y"], &["update", "--urgent"]] {
            assert_eq!(notice_argv(&words(changed)), words(&["record"]), "{changed:?}");
        }
        assert!(notice_argv(&words(&["list", "--json"])).is_empty(), "control: listing changes nothing");
        assert!(notice_argv(&words(&["validate", "a.lolo"])).is_empty());
        assert!(notice_argv(&[]).is_empty(), "edge: no arguments");
    }
}

//! `orb validate --json`'s report: the parse (this crate owns the `.lolo` parser) around the compiler's
//! [`validate_parsed`] pipeline, with source positions handed over through [`SourceLocator`].

use super::{
    detect_language, detect_syntax, load_extra_patterns, load_services_registry, typed_parse_error_to_json,
};
use crate::{SourcePosition, ValidationJsonError, ValidationJsonOutput, ValidationJsonWarning, ValidationStats};
use orbital_compiler::phases::validation::report::{
    passes, prepare_held, prepare_parsed, report_with_findings, validate_held, validate_parsed, CoreParts, HeldResolution, Finding, FindingSeverity, ProgramFinding, Report,
    SourceLocator, SourcePosition as Position, SourceSpan, ValidationInput,
};

struct LoloLocator<'a>(&'a orbital_lolo::LoloSourceMap);

fn span(s: orbital_lolo::Span) -> SourceSpan {
    SourceSpan { line: s.line, col: s.col, len: u32::from(s.len) }
}

impl SourceLocator for LoloLocator<'_> {
    fn locate(&self, path: &str) -> Option<(SourceSpan, bool)> {
        self.0.lookup_detailed(path).map(|(s, exact)| (span(s), exact))
    }
    fn import_span(&self, import: &str) -> Option<SourceSpan> {
        self.0.import_span(import).map(span)
    }
}

/// `.lolo` source facts the lowered schema cannot carry: the pre-bracket app header (a positional version,
/// description/theme/locales/public on loose lines) lowers to the same `.orb`, so only the source can report it.
pub(crate) fn source_findings(content: &str) -> Vec<Finding> {
    if !matches!(detect_syntax(content), super::InputSyntax::Lolo) {
        return Vec::new();
    }
    let Ok(program) = orbital_lolo::parse_str(content) else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    if program.app.legacy_lines {
        findings.push(Finding::new(
            "ORB_L_APP_HEADER_LEGACY".to_string(),
            format!("app:{}", program.app.span.line),
            "the app header writes its modifiers outside its bracket (a positional version, or description/theme/locales/public on loose lines); declare them in the bracket: `app NAME [ version: \"1.0.0\", description: …, theme: …, locales: […], public: … ]`".to_string(),
            Some("`orb format --write <file>` rewrites the header into the bracket form".to_string()),
        ));
    }
    if program.app.name.is_empty() {
        findings.push(Finding::new(
            "ORB_L_APP_HEADER_DESCRIPTION_MISSING".to_string(),
            format!("app:{}", program.app.span.line),
            "the file has no app header, so it declares no `description:`; a program starts with `app NAME [ version: \"1.0.0\", description: \"…\" ]` before its orbitals".to_string(),
            Some("add the app header as the file's first line; `orb reference appheader` shows its syntax".to_string()),
        ));
    } else if program.app.description.as_deref().is_none_or(|d| d.trim().is_empty()) {
        findings.push(Finding::new(
            "ORB_L_APP_HEADER_DESCRIPTION_MISSING".to_string(),
            format!("app:{}", program.app.span.line),
            "the app header declares no `description:`; the behavior catalog lists a behavior by its header alone, so the header must say what the behavior is".to_string(),
            Some("add `description: \"…\"` to the app header bracket".to_string()),
        ));
    }
    findings
}

fn position(p: Position) -> SourcePosition {
    SourcePosition { line: p.line, column: p.column, end_line: p.end_line, end_column: p.end_column, approximate: p.approximate }
}

fn from_json_error(e: ValidationJsonError) -> Finding {
    let at = e.position();
    Finding {
        code: e.code,
        path: e.path,
        message: e.message,
        suggestion: e.suggestion,
        fix_guidance: e.fix_guidance,
        expected_shape: e.expected_shape,
        valid_values: e.valid_values,
        position: at.map(|p| Position {
            line: p.line,
            column: p.column,
            end_line: p.end_line,
            end_column: p.end_column,
            approximate: p.approximate,
        }),
        needs_install: e.needs_install,
        entity: e.entity,
        field: e.field,
    }
}

fn json_error(f: Finding) -> ValidationJsonError {
    ValidationJsonError {
        code: f.code,
        path: f.path,
        message: f.message,
        suggestion: f.suggestion,
        fix_guidance: f.fix_guidance,
        expected_shape: f.expected_shape,
        valid_values: f.valid_values,
        line: None,
        column: None,
        end_line: None,
        end_column: None,
        approximate: false,
        needs_install: f.needs_install,
        entity: f.entity,
        field: f.field,
    }
    .placed(f.position.map(position))
}

fn json_warning(f: Finding) -> ValidationJsonWarning {
    ValidationJsonWarning {
        code: f.code,
        path: f.path,
        message: f.message,
        suggestion: f.suggestion,
        line: None,
        column: None,
        end_line: None,
        end_column: None,
        approximate: false,
        entity: f.entity,
        field: f.field,
    }
    .placed(f.position.map(position))
}

/// The finding for a missing/incompatible installed language data package, when there is one.
fn language_data_finding() -> Option<Finding> {
    let error = super::patterns::ensure_language_ready().err()?;
    Some(from_json_error(super::detect::language_data_json_error(&error)))
}

type Parsed = (String, orbital_core::schema::OrbitalSchema, Option<orbital_lolo::LoloSourceMap>);

/// The file at `path` read and parsed, or the report that refuses it (with the lint's `program_findings` beside a parse error).
fn parsed(path: &std::path::Path, program_findings: &[ProgramFinding], reads: &orbital_core::read_set::ReadRecorder) -> Result<Parsed, Report> {
    let content = reads.read_to_string(path).map_err(|e| {
        Report::refused(Finding {
            code: "FILE_READ_ERROR".to_string(),
            message: format!("Failed to read schema file: {e}"),
            ..Finding::default()
        })
    })?;
    match super::parse_schema_auto_typed_with_map_in(&content, &path.display().to_string(), reads) {
        Ok((schema, source_map)) => Ok((content, schema, source_map)),
        Err(e) => {
            let mut report = Report {
                errors: typed_parse_error_to_json(&e, Some(&content)).into_iter().map(from_json_error).collect(),
                ..Report::default()
            };
            for pf in program_findings {
                let mut f = Finding::new(pf.code.clone(), pf.path.clone(), pf.message.clone(), Some(pf.suggestion.clone()).filter(|s| !s.is_empty()));
                f.valid_values = pf.valid_values.clone();
                f.entity = pf.entity.clone();
                f.field = pf.field.clone();
                match pf.severity {
                    FindingSeverity::Error => report.errors.push(f),
                    FindingSeverity::Warning => report.warnings.push(f),
                }
            }
            Err(report)
        }
    }
}

/// A program's report up to the lint's findings, with the source it was read from and every file the work read.
struct Prepared {
    content: String,
    source_map: Option<orbital_lolo::LoloSourceMap>,
    parts: CoreParts,
    reads: orbital_core::read_set::ReadSet,
}

type PreparedKey = (std::path::PathBuf, Option<std::path::PathBuf>, Option<std::path::PathBuf>);
type PreparedCell = std::sync::Arc<std::sync::OnceLock<Option<std::sync::Arc<Prepared>>>>;

/// The report a `prepare` asked for, by program, held until the next report of that program takes it.
static PREPARED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<PreparedKey, PreparedCell>>> =
    std::sync::LazyLock::new(Default::default);

fn prepared_key(path: &std::path::Path, patterns_path: Option<&std::path::Path>, services_path: Option<&std::path::Path>) -> PreparedKey {
    (path.to_path_buf(), patterns_path.map(std::path::Path::to_path_buf), services_path.map(std::path::Path::to_path_buf))
}

/// The program at `path` validated up to the lint's findings; `None` when it does not get that far (unread, unparsed,
/// refused), which the full report answers itself.
fn prepare(path: &std::path::Path, patterns_path: Option<&std::path::Path>, services_path: Option<&std::path::Path>) -> Option<std::sync::Arc<Prepared>> {
    let reads = orbital_core::read_set::ReadRecorder::new();
    let _epoch = reads.epoch();
    reads.begin();
    reads.note(path);
    let prepared = (|| {
        let extra_patterns = load_extra_patterns(path, patterns_path, &reads);
        if let Some(services) = services_path {
            reads.note(services);
        }
        let service_registry = load_services_registry(services_path).ok()?;
        let mut options = orbital_compiler::CompilerOptions::from_env();
        options.inline.loader_config.reads = reads.clone();
        let (content, schema, source_map) = parsed(path, &[], &reads).ok()?;
        let language = match detect_language(&content) {
            Some(lang) if lang != "en" => orbital_compiler::SchemaLanguage::NonLatin(lang),
            _ => orbital_compiler::SchemaLanguage::English,
        };
        let locator = source_map.as_ref().map(LoloLocator);
        let input = ValidationInput {
            schema,
            resources_beside: Some(path),
            locator: locator.as_ref().map(|l| l as &dyn SourceLocator),
            language,
            path,
            extra_patterns,
            service_registry,
            program_findings: &[],
        };
        let parts = match crate::commands::dev::held_resolution(path, &reads) {
            Some((program, diagnostics, held_reads)) => {
                reads.replay(&held_reads);
                prepare_held(input, HeldResolution { program, diagnostics: &diagnostics }, &options)
            }
            None => prepare_parsed(input, &options),
        }
        .ok()?;
        Some((content, source_map, parts))
    })();
    let reads = reads.end();
    prepared.map(|(content, source_map, parts)| std::sync::Arc::new(Prepared { content, source_map, parts, reads }))
}

/// [`findings_report`] from a prepared program: the lint's findings placed in it, as the full report places them.
fn prepared_report(prepared: &Prepared, program_findings: &[ProgramFinding]) -> Report {
    let locator = prepared.source_map.as_ref().map(LoloLocator);
    let mut report = report_with_findings(&prepared.parts, program_findings, locator.as_ref().map(|l| l as &dyn SourceLocator));
    let mut warnings = source_findings(&prepared.content);
    warnings.append(&mut report.warnings);
    report.warnings = warnings;
    report
}

/// `program/validate { report, prepare: true }`: the report of the program at `path` without lint findings, while the
/// work up to them is held for the next report of the program (the one carrying the lint's findings), so a caller
/// runs it beside its lint. That report takes it when every file it read is unchanged, and waits for it while it runs.
pub(crate) fn prepared_validation_report(
    path: &std::path::Path,
    patterns_path: Option<&std::path::Path>,
    services_path: Option<&std::path::Path>,
    deny_warnings: bool,
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<ValidationJsonOutput> {
    if language_data_finding().is_some() || orbital_compiler::phases::validation::report::discovery_refusal(&orbital_compiler::CompilerOptions::from_env()).is_some() {
        return validation_report_reading(path, patterns_path, services_path, deny_warnings, &[], reads);
    }
    let cell = PreparedCell::default();
    PREPARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(prepared_key(path, patterns_path, services_path), std::sync::Arc::clone(&cell));
    match cell.get_or_init(|| prepare(path, patterns_path, services_path)) {
        Some(prepared) => {
            reads.replay(&prepared.reads);
            Ok(json_output(prepared_report(prepared, &[]), deny_warnings))
        }
        None => validation_report_reading(path, patterns_path, services_path, deny_warnings, &[], reads),
    }
}

/// The report for the file at `path`: discovery, read, parse, then the compiler pipeline. Never bails on a finding;
/// a failure that stops validation is the report's one error. A report a `prepare` holds for the program is taken
/// (waited for while it runs) when every file it read is unchanged.
pub(crate) fn findings_report(
    path: &std::path::Path,
    patterns_path: Option<&std::path::Path>,
    services_path: Option<&std::path::Path>,
    program_findings: &[ProgramFinding],
) -> anyhow::Result<Report> {
    findings_report_reading(path, patterns_path, services_path, program_findings, Resolution::Held, &orbital_core::read_set::ReadRecorder::new())
}

/// Which resolution a report reads: the one held for the program where it was read, or its own.
#[derive(Clone, Copy, PartialEq)]
enum Resolution {
    Held,
    #[cfg(test)]
    Own,
}

fn findings_report_reading(
    path: &std::path::Path,
    patterns_path: Option<&std::path::Path>,
    services_path: Option<&std::path::Path>,
    program_findings: &[ProgramFinding],
    resolution: Resolution,
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<Report> {
    let _epoch = reads.epoch();
    if let Some(refused) = language_data_finding() {
        reads.note_unrepeatable("the installed language data");
        return Ok(Report::refused(refused));
    }
    let extra_patterns = load_extra_patterns(path, patterns_path, reads);
    if let Some(services) = services_path {
        reads.note(services);
    }
    let service_registry = load_services_registry(services_path)?;
    let mut options = orbital_compiler::CompilerOptions::from_env();
    options.inline.loader_config.reads = reads.clone();
    if let Some(refused) = orbital_compiler::phases::validation::report::discovery_refusal(&options) {
        reads.note_unrepeatable("the discovery of the installed packages");
        return Ok(Report::refused(refused));
    }
    let held = PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&prepared_key(path, patterns_path, services_path));
    if let Some(prepared) = held.and_then(|cell| cell.get_or_init(|| None).clone()).filter(|prepared| reads.is_current(&prepared.reads)) {
        reads.replay(&prepared.reads);
        return Ok(prepared_report(&prepared, program_findings));
    }
    let (content, schema, source_map) = match parsed(path, program_findings, reads) {
        Ok(parsed) => parsed,
        Err(refused) => return Ok(refused),
    };
    let language = match detect_language(&content) {
        Some(lang) if lang != "en" => orbital_compiler::SchemaLanguage::NonLatin(lang),
        _ => orbital_compiler::SchemaLanguage::English,
    };
    let locator = source_map.as_ref().map(LoloLocator);
    let input = ValidationInput {
        schema,
        resources_beside: Some(path),
        locator: locator.as_ref().map(|l| l as &dyn SourceLocator),
        language,
        path,
        extra_patterns,
        service_registry,
        program_findings,
    };
    let held = (resolution == Resolution::Held).then(|| crate::commands::dev::held_resolution(path, reads)).flatten();
    let mut report = match held {
        Some((program, diagnostics, _)) => validate_held(input, HeldResolution { program, diagnostics: &diagnostics }, &options),
        None => validate_parsed(input, &options),
    };
    let mut warnings = source_findings(&content);
    warnings.append(&mut report.warnings);
    report.warnings = warnings;
    Ok(report)
}

/// The report of the program's `ORB_I18N_*` catalog findings alone, as the full report carries them: the file is read and
/// lowered, then checked against its own catalogs with no inline, lint or validator (a locale-only change's check).
pub(crate) fn catalog_validation_report(path: &std::path::Path, deny_warnings: bool) -> anyhow::Result<ValidationJsonOutput> {
    let report = match language_data_finding() {
        Some(refused) => Report::refused(refused),
        None => match parsed(path, &[], &orbital_core::read_set::ReadRecorder::new()) {
            Ok((_, schema, _)) => orbital_compiler::phases::validation::report::catalog_report(&schema, path),
            Err(refused) => refused,
        },
    };
    Ok(json_output(report, deny_warnings))
}

fn json_output(report: Report, deny_warnings: bool) -> ValidationJsonOutput {
    let errors: Vec<ValidationJsonError> = report.errors.into_iter().map(json_error).collect();
    let warnings: Vec<ValidationJsonWarning> = report.warnings.into_iter().map(json_warning).collect();
    ValidationJsonOutput {
        success: true,
        valid: passes(errors.len(), warnings.len(), deny_warnings),
        errors: (!errors.is_empty()).then_some(errors),
        warnings: (!warnings.is_empty()).then_some(warnings),
        stats: report.stats.map(|s| ValidationStats {
            orbitals: s.orbitals,
            entities: s.entities,
            traits: s.traits,
            pages: s.pages,
        }),
    }
}

/// `orb validate --json`'s report as a value: what the CLI prints and `orb mcp` returns.
pub(crate) fn validation_report(
    path: &std::path::Path,
    patterns_path: Option<&std::path::Path>,
    services_path: Option<&std::path::Path>,
    deny_warnings: bool,
    program_findings: &[ProgramFinding],
) -> anyhow::Result<ValidationJsonOutput> {
    validation_report_reading(path, patterns_path, services_path, deny_warnings, program_findings, &orbital_core::read_set::ReadRecorder::new())
}

/// [`validation_report`] noting every file it reads on `reads`.
pub(crate) fn validation_report_reading(
    path: &std::path::Path,
    patterns_path: Option<&std::path::Path>,
    services_path: Option<&std::path::Path>,
    deny_warnings: bool,
    program_findings: &[ProgramFinding],
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<ValidationJsonOutput> {
    Ok(json_output(findings_report_reading(path, patterns_path, services_path, program_findings, Resolution::Held, reads)?, deny_warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "\norbital Foo {\n  entity Bar {\n    id : string!\n  }\n}\n";

    #[test]
    fn a_loose_line_header_is_reported_once() {
        let found = source_findings(&format!("app Foo \"1.0.0\"\n\"Desc\"\ntheme \"orb-light\"\n{BODY}"));
        assert_eq!(found.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), vec!["ORB_L_APP_HEADER_LEGACY"]);
        assert_eq!(found[0].path, "app:1");
    }

    #[test]
    fn control_the_bracket_header_is_clean() {
        assert!(source_findings(&format!("app Foo [version: \"1.0.0\", description: \"Desc\", theme: \"orb-light\"]\n{BODY}")).is_empty());
        let bare: Vec<String> = source_findings(&format!("app Foo\n{BODY}")).into_iter().map(|f| f.code).collect();
        assert_eq!(bare, vec!["ORB_L_APP_HEADER_DESCRIPTION_MISSING".to_string()], "a header with no description is reported, and only that");
        assert!(source_findings("{\"name\":\"Foo\",\"orbitals\":[]}").is_empty());
    }

    #[test]
    fn a_file_with_no_app_header_is_told_to_start_with_one() {
        let found = source_findings(BODY);
        assert_eq!(found.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), vec!["ORB_L_APP_HEADER_DESCRIPTION_MISSING"]);
        assert!(found[0].message.starts_with("the file has no app header"), "{}", found[0].message);
        assert!(found[0].suggestion.as_deref().unwrap_or("").contains("orb reference appheader"), "{:?}", found[0].suggestion);
        let bare = source_findings(&format!("app Foo\n{BODY}"));
        assert!(bare[0].message.starts_with("the app header declares no `description:`"), "control: a header without a description keeps its own wording");
    }

    /// What a report of the program at `path` read, recorded as a command that keeps its answer records it.
    fn read_by_a_report(path: &std::path::Path) -> orbital_core::read_set::ReadSet {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let reads = orbital_core::read_set::ReadRecorder::new();
        reads.begin();
        validation_report_reading(path, None, None, false, &[], &reads).expect("report");
        reads.end()
    }

    #[test]
    fn a_report_records_every_file_that_can_change_it() {
        let current = |set: &orbital_core::read_set::ReadSet| orbital_core::read_set::ReadRecorder::new().is_current(set);
        type Change = fn(&std::path::Path);
        let changes: [(&str, Change); 5] = [
            ("the program", |dir| std::fs::write(dir.join("foo.lolo"), format!("app Foo [version: \"1.0.0\", description: \"Other\"]\n{BODY}")).unwrap()),
            ("a catalog's text", |dir| std::fs::write(dir.join("locales/en/Foo.json"), "{\"a\":\"b\"}").unwrap()),
            ("a new locale", |dir| {
                std::fs::create_dir_all(dir.join("locales/sl")).unwrap();
                std::fs::write(dir.join("locales/sl/Foo.json"), "{}").unwrap();
            }),
            ("a patterns file that was not there", |dir| std::fs::write(dir.join("patterns.json"), "{}").unwrap()),
            ("a design system's patterns", |dir| {
                std::fs::create_dir_all(dir.join("design-system")).unwrap();
                std::fs::write(dir.join("design-system/patterns.json"), "{}").unwrap();
            }),
        ];
        for (what, change) in changes {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("locales/en")).unwrap();
            std::fs::write(dir.path().join("locales/en/Foo.json"), "{}").unwrap();
            let path = dir.path().join("foo.lolo");
            std::fs::write(&path, format!("app Foo [version: \"1.0.0\", description: \"Desc\", locales: [en]]\n{BODY}")).unwrap();
            let reads = read_by_a_report(&path);
            assert_eq!(reads.unrepeatable(), None);
            assert!(current(&reads), "control: nothing changed before {what}");
            change(dir.path());
            assert!(!current(&reads), "{what} changed, so the report does not hold any more");
        }
    }

    /// The program's inline passes while `run` runs on this thread, and what `run` answered.
    fn counting_inlines<R>(run: impl FnOnce() -> R) -> (R, usize) {
        use tracing_subscriber::layer::SubscriberExt;
        struct Inlines(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Inlines {
            fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, _: &tracing::span::Id, _: tracing_subscriber::layer::Context<'_, S>) {
                if attrs.metadata().name() == "inline" {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(Inlines(std::sync::Arc::clone(&count)));
        let answer = tracing::subscriber::with_default(subscriber, run);
        (answer, count.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn program_beside_std(fixture: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture);
        let dir = tempfile::tempdir_in(source.parent().expect("fixtures")).expect("tmp");
        let file = dir.path().join(fixture);
        std::fs::copy(&source, &file).expect("copy");
        (dir, file)
    }

    #[test]
    fn validating_a_program_the_lint_already_read_inlines_it_no_second_time() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let (_dir, file) = program_beside_std("composed-entity-knob-set.lolo");
        let (read, inlines) = counting_inlines(|| crate::commands::dev::resolved_file(&file).map(|_| ()));
        read.expect("the lint reads the program");
        assert!(inlines > 0, "control: reading the program inlines it");
        let (report, inlines) = counting_inlines(|| prepared_validation_report(&file, None, None, false, &orbital_core::read_set::ReadRecorder::new()).expect("report"));
        assert!(report.valid, "{:?}", report.errors);
        let serving = orbital_core::runtime::memory_release::serving();
        assert_eq!(inlines == 0, !serving, "validation reads the resolution the lint read; a server holds none and inlines its own");
    }

    #[test]
    fn a_reused_resolution_reports_what_a_second_one_reports() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let codes = |r: &Report| (format!("{:?}", r.errors), format!("{:?}", r.warnings));
        for fixture in ["compile-invalid.lolo", "emit-null-literal.lolo", "composed-entity-knob-set.lolo", "composed-entity-knob-unset.lolo"] {
            let (_dir, file) = program_beside_std(fixture);
            let own = findings_report_reading(&file, None, None, &[], Resolution::Own, &Default::default()).expect("report");
            crate::commands::dev::resolved_file(&file).expect("the lint reads the program");
            let (held, inlines) = counting_inlines(|| findings_report_reading(&file, None, None, &[], Resolution::Held, &Default::default()).expect("report"));
            assert_eq!(codes(&held), codes(&own), "{fixture}");
            let serving = orbital_core::runtime::memory_release::serving();
            assert_eq!(inlines == 0, !serving, "{fixture}: the report read the held resolution, unless serving");
        }
    }

    #[test]
    fn a_composed_trait_whose_entity_knob_names_no_entity_of_the_program_is_one_error() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let fixture = |name: &str| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        let report = validation_report(&fixture("composed-entity-knob-unset.lolo"), None, None, false, &[]).expect("report");
        let errors = report.errors.expect("errors");
        assert_eq!(errors.len(), 1, "one root error, none from inside the composed body: {errors:?}");
        assert_eq!(errors[0].code, "ORB_T_CONFIG_SHAPE_MISMATCH", "{errors:?}");
        assert!(errors[0].message.contains("rowEntity") && errors[0].message.contains("StatsRow"), "{}", errors[0].message);

        let control = validation_report(&fixture("composed-entity-knob-set.lolo"), None, None, false, &[]).expect("report");
        assert!(control.valid, "control: the knob set to an entity of the program validates: {:?}", control.errors);

        let id_ref = |orbital: &str| ProgramFinding {
            code: "ORB_ID_UNKNOWN_REF".into(),
            path: format!("orbitals[0 ({orbital})].traits[1].entityRefIds[StatsRow]"),
            message: "id matches no arena node nor ledger entry".into(),
            suggestion: String::new(),
            severity: FindingSeverity::Error,
            valid_values: None,
            entity: None,
            field: None,
        };
        let with_lint = validation_report(&fixture("composed-entity-knob-unset.lolo"), None, None, false, &[id_ref("PlantCareOrbital")]).expect("report");
        let lint_errors = with_lint.errors.expect("errors");
        assert_eq!(lint_errors.len(), 1, "the lint's unknown ref under the unresolved trait follows from the root error: {lint_errors:?}");
        let bound = validation_report(&fixture("composed-entity-knob-set.lolo"), None, None, false, &[id_ref("PlantCareOrbital")]).expect("report");
        assert!(
            bound.errors.unwrap_or_default().iter().any(|e| e.code == "ORB_ID_UNKNOWN_REF"),
            "control: the same lint finding under a trait whose entity setting resolves is reported"
        );

        let unset = validation_report(&fixture("composed-entity-knob-empty.lolo"), None, None, false, &[]).expect("report");
        let unbound = unset.errors.unwrap_or_default().into_iter().filter(|e| e.message.contains("which this program does not declare")).collect::<Vec<_>>();
        assert!(unbound.is_empty(), "control: a knob left at the atom's empty default names no entity: {unbound:?}");
    }

    #[test]
    fn a_program_that_does_not_parse_carries_its_span() {
        let path = std::env::temp_dir().join(format!("orb-validation-{}-unparseable.lolo", std::process::id()));
        std::fs::write(&path, "app probe [ this does not parse").unwrap();
        let report = validation_report(&path, None, None, false, &[]).expect("report");
        let errors = report.errors.expect("errors");
        assert!(errors[0].position().is_some(), "{errors:?}");
        assert!(!report.valid);
    }

    fn lint_finding(severity: FindingSeverity) -> ProgramFinding {
        ProgramFinding { code: "LINT_PASSED".into(), path: "app".into(), message: "the lint ran".into(), suggestion: String::new(), severity, valid_values: None, entity: None, field: None }
    }

    #[test]
    fn a_program_that_does_not_parse_still_reports_the_findings_the_lint_passed() {
        let path = std::env::temp_dir().join(format!("orb-validation-{}-unparseable-lint.lolo", std::process::id()));
        std::fs::write(&path, "app probe [ this does not parse").unwrap();
        let findings = [lint_finding(FindingSeverity::Error), lint_finding(FindingSeverity::Warning)];
        let report = validation_report(&path, None, None, false, &findings).expect("report");
        let errors = report.errors.expect("errors");
        assert!(errors.iter().any(|e| e.code == "LINT_PASSED"), "{errors:?}");
        assert!(errors.iter().any(|e| e.position().is_some()), "{errors:?}");
        assert!(report.warnings.expect("warnings").iter().any(|w| w.code == "LINT_PASSED"));
    }

    #[test]
    fn control_a_program_that_does_not_parse_reports_no_lint_findings_when_the_lint_passed_none() {
        let path = std::env::temp_dir().join(format!("orb-validation-{}-unparseable-nolint.lolo", std::process::id()));
        std::fs::write(&path, "app probe [ this does not parse").unwrap();
        let report = validation_report(&path, None, None, false, &[]).expect("report");
        assert!(report.errors.expect("errors").iter().all(|e| e.code != "LINT_PASSED"));
        assert!(report.warnings.is_none());
    }

    fn translated_program(name: &str, transition_to: &str, ar: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orb-validation-{}-{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("locales/en")).unwrap();
        std::fs::create_dir_all(dir.join("locales/ar")).unwrap();
        let program = serde_json::json!({"name":"probe","version":"1.0.0","description":"probe","locales":["en","ar"],"orbitals":[{"name":"Probe",
            "entity":{"name":"Item","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},
            "traits":[{"name":"Counter","linkedEntity":"Item","stateMachine":{
              "states":[{"name":"idle","isInitial":true}],"events":[{"key":"GO"}],
              "transitions":[{"from":"idle","to":transition_to,"event":"GO","effects":[["render-ui","main",{"type":"alert","title":["i18n/t","probe:hello"]}]]}]}}]}]});
        let path = dir.join("program.orb");
        std::fs::write(&path, program.to_string()).unwrap();
        std::fs::write(dir.join("locales/en/probe.json"), r#"{"hello":"Hi"}"#).unwrap();
        std::fs::write(dir.join("locales/ar/probe.json"), ar.unwrap_or("{}")).unwrap();
        path
    }

    fn codes(errors: Option<Vec<ValidationJsonError>>) -> Vec<String> {
        errors.unwrap_or_default().into_iter().map(|e| e.code).collect()
    }

    #[test]
    fn the_catalog_report_answers_the_catalog_findings_the_full_report_carries() {
        let path = translated_program("catalog-untranslated", "idle", None);
        let catalogs = catalog_validation_report(&path, false).expect("catalog report");
        assert_eq!(codes(catalogs.errors), vec!["ORB_I18N_KEY_UNTRANSLATED".to_string()]);
        assert!(!catalogs.valid);
        let full = codes(validation_report(&path, None, None, false, &[]).expect("report").errors);
        assert!(full.contains(&"ORB_I18N_KEY_UNTRANSLATED".to_string()), "{full:?}");
    }

    #[test]
    fn control_a_translated_program_has_a_clean_catalog_report() {
        let path = translated_program("catalog-translated", "idle", Some(r#"{"hello":"أهلا"}"#));
        let catalogs = catalog_validation_report(&path, true).expect("catalog report");
        assert!(catalogs.errors.is_none() && catalogs.warnings.is_none(), "{:?}", catalogs.errors);
        assert!(catalogs.valid);
    }

    #[test]
    fn edge_the_catalog_report_runs_no_validator() {
        let path = translated_program("catalog-broken-machine", "nowhere", Some(r#"{"hello":"أهلا"}"#));
        assert!(catalog_validation_report(&path, true).expect("catalog report").valid);
        assert!(!validation_report(&path, None, None, true, &[]).expect("report").valid, "the full report sees the unknown state");
    }

    #[test]
    fn edge_the_catalog_report_still_refuses_a_program_that_does_not_parse() {
        let path = std::env::temp_dir().join(format!("orb-validation-{}-catalog-unparseable.lolo", std::process::id()));
        std::fs::write(&path, "app probe [ this does not parse").unwrap();
        let report = catalog_validation_report(&path, false).expect("catalog report");
        assert!(!report.valid);
        assert!(report.errors.expect("errors")[0].position().is_some());
    }

    #[test]
    fn a_missing_file_is_one_file_read_error() {
        let path = std::env::temp_dir().join(format!("orb-validation-{}-absent.lolo", std::process::id()));
        let errors = validation_report(&path, None, None, false, &[]).expect("report").errors.expect("errors");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "FILE_READ_ERROR");
    }
}

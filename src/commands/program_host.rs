//! Th native host of the language trio's server effects (`program/read|print|validate`, `behavior/catalog|describe|
//! source|resolve`): the kernel's `SubstrateHandler` answered by `orb`'s own functions, in process. Its JS twin is
//! `runProgramEffect` in `@almadar/runtime` (`host/program`), which runs these same functions through the `orb`
//! commands (`emit orb`, `emit lolo`, `stamp` + `validate --json --deny-warnings`, `behaviors catalog|describe|source
//! --json`, `resolve`); each answer here is the value those commands print, staged the same way.

use crate::reflect::{self, DescribeTarget};
use orbital_core::effects::executor::{SubstrateFailure, SubstrateHandler};
use orbital_core::operator_options::{BehaviorCatalogOptions, BehaviorCatalogScope, OptionError, ProgramReadInspection};
use orbital_core::Value;
use std::path::{Path, PathBuf};

/// The program host of the project `orb` runs in: behavior specifiers and relative imports resolve from the process's
/// working directory, as the `orb` commands resolve them.
pub(crate) struct ProgramHost;

pub(super) fn failure(message: impl Into<String>) -> SubstrateFailure {
    SubstrateFailure {
        message: message.into(),
        errors: Vec::new(),
    }
}

fn parsed_text(text: &str, path: &Path) -> anyhow::Result<orbital_core::OrbitalSchema> {
    crate::utils::parse_schema_auto(text, &path.display().to_string()).map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", path.display(), e))
}

/// The program text at `path`, parsed (`.lolo`, an unresolved `.orb` or a resolved one).
fn parsed(path: &Path) -> anyhow::Result<orbital_core::OrbitalSchema> {
    let content = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path.display(), e))?;
    crate::utils::parse_schema_auto(&content, &path.display().to_string()).map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", path.display(), e))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PrintTarget {
    Orb,
    Ts,
    Lolo,
    Manifest,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum PrintFormat {
    Stream,
    Markdown,
    Json,
    Raw,
}

struct PrintRequest {
    target: PrintTarget,
    path: PathBuf,
    section: Option<String>,
    output: Option<PathBuf>,
    format: Option<PrintFormat>,
    only: Option<String>,
    map: bool,
    unit: Option<String>,
    out: Option<PathBuf>,
    signer: Option<(PathBuf, String)>,
    theme_sheet: Option<serde_json::Value>,
}

#[derive(Default)]
struct Printed {
    stdout: String,
    stderr: String,
}

impl Printed {
    fn note(&mut self, line: &str) {
        self.stderr.push_str(line);
        self.stderr.push('\n');
    }

    fn write(&mut self, text: &str, file: Option<&Path>) -> anyhow::Result<()> {
        match file {
            Some(file) => std::fs::write(file, text).map_err(|e| anyhow::anyhow!("Failed to write {}: {e}", file.display())),
            None => {
                self.stdout.push_str(text);
                if !text.ends_with('\n') {
                    self.stdout.push('\n');
                }
                Ok(())
            }
        }
    }
}

/// The lowered program of `source` as a value, keys in declaration order.
fn orb_value(source: &str, source_path: &str, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::to_value(crate::utils::parse_schema_auto_in(source, source_path, reads)?)?)
}

/// The program as `.lolo` text.
fn lolo_text(source: &str, source_path: &str) -> anyhow::Result<String> {
    orbital_lolo::schema_to_lolo(&crate::utils::parse_schema_auto(source, source_path)?).map_err(|e| anyhow::anyhow!("{source_path}: {e}"))
}

impl PrintRequest {
    fn print(&self, printed: &mut Printed) -> anyhow::Result<()> {
        let source = std::fs::read_to_string(&self.path).map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", self.path.display()))?;
        let source_path = self.path.display().to_string();
        match self.target {
            PrintTarget::Orb => self.print_orb(&source, &source_path, printed),
            PrintTarget::Lolo => Ok(printed.write(&lolo_text(&source, &source_path)?, self.output.as_deref())?),
            PrintTarget::Manifest => self.print_manifest(&source, &source_path, printed),
            PrintTarget::Ts => self.print_code(&source, &source_path, printed),
        }
    }

    fn print_orb(&self, source: &str, source_path: &str, printed: &mut Printed) -> anyhow::Result<()> {
        let prior = self
            .output
            .as_deref()
            .filter(|p| p.exists())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| orbital_core::schema::parse_schema(&crate::utils::translate_schema_content(&s)).ok());
        let schema = crate::utils::parse_schema_auto_anchored(source, source_path, prior.as_ref())?;
        printed.write(&orbital_lolo::program::canonical_orb_json(&schema)?, self.output.as_deref())?;
        let (Some(out), true) = (self.output.as_deref(), schema.locales.as_ref().is_some_and(|l| !l.is_empty())) else { return Ok(()) };
        let program_dir = Path::new(source_path).parent().unwrap_or(Path::new("."));
        let out_dir = out.parent().unwrap_or(Path::new("."));
        for locale in schema.locales.iter().flatten() {
            let file = Path::new("locales").join(locale.as_str()).join(format!("{}.json", schema.name));
            let (from, to) = (program_dir.join(&file), out_dir.join(&file));
            if from.exists() && from.canonicalize().ok() != to.canonicalize().ok() {
                std::fs::create_dir_all(to.parent().unwrap_or(out_dir))?;
                std::fs::copy(&from, &to).map_err(|e| anyhow::anyhow!("Failed to copy {} to {}: {e}", from.display(), to.display()))?;
            }
        }
        Ok(())
    }

    fn print_manifest(&self, source: &str, source_path: &str, printed: &mut Printed) -> anyhow::Result<()> {
        use orbital_core::sandbox_manifest as manifest;
        if self.output.is_some() {
            anyhow::bail!("`orb emit manifest` writes one file per unit: use --out <dir>, not --output");
        }
        let signer = match &self.signer {
            Some((path, key_id)) => {
                let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", path.display()))?;
                let seed = manifest::parse_seed(&text).ok_or_else(|| anyhow::anyhow!("{}: the seed must be 64 hex characters", path.display()))?;
                Some((seed, key_id.as_str()))
            }
            None => None,
        };
        crate::utils::require_language_data()?;
        let schema = crate::utils::parse_schema_auto(source, source_path)?;
        let digest = manifest::sha256_hex(orbital_lolo::program::canonical_orb_json(&schema)?.as_bytes());
        let (resolved, _, _) = orbital_compiler::phases::lazy::resolve_program_with_path(
            schema,
            &orbital_compiler::CompilerOptions::from_env(),
            Some(Path::new(source_path)),
        )
        .map_err(|e| anyhow::anyhow!("resolve orb schema: {e}"))?;
        let mut resolved = resolved;
        orbital_core_eval::link::link(&mut resolved).map_err(|e| anyhow::anyhow!("link orb schema: {e}"))?;
        let units = match &self.unit {
            Some(unit) => vec![unit.clone()],
            None => manifest::unit_names(&resolved),
        };
        if units.is_empty() {
            anyhow::bail!("{source_path}: `deployment` declares no units");
        }
        if self.out.is_none() && units.len() > 1 {
            anyhow::bail!("{source_path} has {} units ({}): pass --out <dir> or --unit <name>", units.len(), units.join(", "));
        }
        for unit in &units {
            let built = manifest::Manifest::build(&resolved, unit, &digest).map_err(|e| anyhow::anyhow!("{source_path}: {e}"))?;
            let rendered = match signer {
                Some((seed, key_id)) => manifest::sign_manifest(&built.to_unsigned_json(), key_id, &seed).map_err(|e| anyhow::anyhow!("{e}"))?,
                None => serde_json::to_string_pretty(&built.to_unsigned_json())?,
            };
            match &self.out {
                Some(dir) => {
                    std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("Failed to create {}: {e}", dir.display()))?;
                    printed.write(&rendered, Some(&dir.join(format!("{unit}.manifest.json"))))?;
                }
                None => printed.write(&rendered, None)?,
            }
            if signer.is_none() {
                printed.note(&format!("orb: manifest for unit `{unit}` is UNSIGNED (no --sign-key); the io-gate refuses it until `io-gate sign` signs it"));
            }
        }
        Ok(())
    }

    fn print_code(&self, source: &str, source_path: &str, printed: &mut Printed) -> anyhow::Result<()> {
        use orbital_lolo::program::generated::{self, Format, Only, Section};
        crate::utils::require_language_data()?;
        let schema = crate::utils::parse_schema_auto(source, source_path)?;
        let mut compiler_options = orbital_compiler::CompilerOptions::from_env();
        compiler_options.service_runtimes = Some(crate::utils::load_services_registry(None)?.runtimes);
        let unresolved = schema.clone();
        let module = orbital_compiler::phases::compile_schema(schema, &compiler_options).map_err(|e| anyhow::anyhow!("Schema compilation failed: {e}"))?;
        let options = orbital_compiler::GenerateOptions { compiler: compiler_options, ..Default::default() };
        let program_path = Path::new(source_path);
        let (resolved, _, _) = orbital_compiler::phases::lazy::resolve_program_with_path(
            unresolved,
            &orbital_compiler::CompilerOptions::from_env(),
            Some(program_path),
        )
        .map_err(|e| anyhow::anyhow!("Failed to resolve schema for the browser store: {e}"))?;
        let mut shell_options = std::collections::BTreeMap::new();
        if let Some(sheet) = &self.theme_sheet {
            shell_options.insert(orbital_core::runtime::theme::THEME_SHEET_OPTION.to_string(), sheet.clone());
        }
        let output = crate::utils::shell_programs::emit("typescript", &module, Some(resolved), None, program_path, &options, shell_options)?;
        let section = self.section.as_deref().map(Section::parse).transpose().map_err(|e| anyhow::anyhow!(e))?.unwrap_or(Section::All);
        let only = self.only.as_deref().map(Only::parse_list).transpose().map_err(|e| anyhow::anyhow!(e))?;
        let files = generated::select(&output.files, &section, only.as_deref());
        if files.is_empty() {
            printed.note(&format!("warning: selector {} matched zero generated files", self.section.as_deref().unwrap_or("(default)")));
        }
        let format = match (self.format, self.output.as_deref().and_then(|p| p.extension()).and_then(|e| e.to_str())) {
            (Some(PrintFormat::Stream), _) => Format::Stream,
            (Some(PrintFormat::Markdown), _) => Format::Markdown,
            (Some(PrintFormat::Json), _) => Format::Json,
            (Some(PrintFormat::Raw), _) => Format::Raw,
            (None, Some("md" | "markdown")) => Format::Markdown,
            (None, Some("json")) => Format::Json,
            (None, _) => Format::Stream,
        };
        let rendered = generated::render(&files, format)?;
        if self.map && matches!(format, Format::Stream | Format::Markdown | Format::Raw) {
            self.print_map(source, source_path, &files, &rendered, printed)?;
        }
        printed.write(&rendered, self.output.as_deref())?;
        Ok(())
    }

    fn print_map(
        &self,
        orb_source: &str,
        orb_path: &str,
        files: &[&orbital_core::generate::GeneratedFile],
        rendered: &str,
        printed: &mut Printed,
    ) -> anyhow::Result<()> {
        use base64::Engine;
        let spans = orbital_lolo::orb_json::OrbSpans::scan(orb_source);
        let anchor = files.iter().find_map(|f| orbital_lolo::program::generated::anchor(f).and_then(|(kind, name)| spans.lookup(kind, &name)));
        match (self.output.as_deref(), anchor) {
            (Some(out), Some(range)) => {
                let mut map_path = out.as_os_str().to_owned();
                map_path.push(".map");
                let map_path = PathBuf::from(map_path);
                std::fs::write(&map_path, orbital_lolo::orb_json::source_map_v3(rendered, orb_source, orb_path, &range))
                    .map_err(|e| anyhow::anyhow!("Failed to write {}: {e}", map_path.display()))?;
                printed.note(&format!("source map: {}", map_path.display()));
            }
            (Some(_), None) => printed.note("warning: --map: no tracked node found in selected files; map skipped"),
            (None, Some(range)) => {
                let map = orbital_lolo::orb_json::source_map_v3(rendered, orb_source, orb_path, &range);
                let b64 = base64::engine::general_purpose::STANDARD.encode(map.as_bytes());
                printed.stdout.push_str(&format!("//# sourceMappingURL=data:application/json;base64,{b64}\n"));
            }
            (None, _) => {}
        }
        Ok(())
    }
}

/// `content` pretty-printed in the syntax it is written in: `.lolo` through the authored-AST formatter (comments kept),
/// `.orb` JSON with sorted keys. `label` names it in errors.
pub(crate) fn formatted_text(content: &str, label: &str) -> anyhow::Result<String> {
    use crate::utils::{detect_syntax, InputSyntax};
    Ok(match detect_syntax(content) {
        InputSyntax::Lolo => {
            let program = orbital_lolo::parse_str(content).map_err(|e| anyhow::anyhow!("Parse error in {}: {:?}", label, e))?;
            orbital_lolo::format_program(&program)
        }
        InputSyntax::OrbJson => {
            let value: serde_json::Value = orbital_core::json_value::from_json_str(content).map_err(|e| anyhow::anyhow!("Invalid JSON in {}: {}", label, e))?;
            serde_json::to_string_pretty(&orbital_core::util::canonical_json(&value))?
        }
    })
}

/// What `program/read { stamp }` answers for the `.orb` at `path`: ids and ledger minted by the one `stamp_identity`
/// authority (`prior` anchors id reuse; `imports_dir` resolves cross-file id edges), keys sorted.
#[cfg(test)]
fn stamped_json(path: &Path, prior_path: Option<&Path>, imports_dir: Option<&Path>) -> anyhow::Result<String> {
    stamped_text(&stamped_schema(path, prior_path, imports_dir)?)
}

/// The stamped program as `orb stamp` prints it: canonical, pretty, every shared part written where it is held.
fn stamped_text(schema: &orbital_core::OrbitalSchema) -> anyhow::Result<String> {
    let value = serde_json::to_value(schema).map_err(|e| anyhow::anyhow!("Failed to serialize stamped schema: {}", e))?;
    Ok(serde_json::to_string_pretty(&orbital_core::util::canonical_json(&value))?)
}

/// The program at `path` with its ids and ledger stamped, held as read (G-ORBITAL-CORE-376: written out only where a
/// reader asks for the text).
fn stamped_schema(path: &Path, prior_path: Option<&Path>, imports_dir: Option<&Path>) -> anyhow::Result<orbital_core::OrbitalSchema> {
    use orbital_compiler::loader::{ExternalOrbitalLoader, LoaderConfig};
    let load = |path: &Path, what: &str| -> anyhow::Result<orbital_core::OrbitalSchema> {
        let content = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {what}{}: {e}", path.display()))?;
        orbital_core::schema::parse_schema(&crate::utils::translate_schema_content(&content))
            .map_err(|e| anyhow::anyhow!("Failed to parse {what}{}: {e}", path.display()))
    };
    let mut schema = load(path, "")?;
    let prior = prior_path.map(|p| load(p, "prior ")).transpose()?;
    orbital_lolo::stamp_schema_identity(&mut schema, prior.as_ref(), &Default::default())?;
    if let Some(dir) = imports_dir {
        let packages = discover_packages(dir)?;
        let mut loader = ExternalOrbitalLoader::new(LoaderConfig { base_path: dir.to_path_buf(), packages, ..Default::default() });
        orbital_compiler::resolve_cross_file_id_edges(&mut schema, &mut loader)
            .map_err(|e| anyhow::anyhow!("Failed to resolve cross-file id edges: {}", e))?;
    }
    Ok(schema)
}

/// The behavior packages installed for `dir` (its own, then the user store).
pub(crate) fn discover_packages(dir: &Path) -> anyhow::Result<Vec<orbital_core::behavior_packages::BehaviorPackage>> {
    let user_store = orbital_core::behavior_packages::user_store_dir().unwrap_or_else(|| dir.to_path_buf());
    orbital_core::behavior_packages::discover(dir, &user_store).map_err(|e| anyhow::anyhow!("failed to discover behavior packages: {e}"))
}

/// The file and owning package a behavior specifier resolves to from the working directory.
fn which(spec: &str) -> anyhow::Result<Result<(PathBuf, String), String>> {
    use orbital_compiler::loader::{ExternalOrbitalLoader, LoaderConfig};
    let cwd = std::env::current_dir()?;
    let mut loader = ExternalOrbitalLoader::new(LoaderConfig { packages: discover_packages(&cwd)?, base_path: cwd, ..Default::default() });
    Ok(loader.resolve_owned(&reflect::read_specifier(spec)).map(|(path, owner)| (path, owner.to_string())).map_err(|e| e.to_string()))
}

/// The sidecar fetcher: `ureq`, with the request url (a capability token) never in an error.
pub(crate) struct UreqFetcher;

impl orbital_core::sidecar_store::SidecarFetcher for UreqFetcher {
    fn fetch(&self, url: &str, sink: &mut dyn std::io::Write) -> Result<(), String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(30))
            .timeout_read(std::time::Duration::from_secs(300))
            .build();
        let response = agent.get(url).call().map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
            ureq::Error::Transport(t) => format!("transport error: {}", t.kind()),
        })?;
        std::io::copy(&mut response.into_reader(), sink).map(|_| ()).map_err(|e| format!("download interrupted: {:?}", e.kind()))
    }
}

/// Where a package's resolved `orb.vectors` snapshot sits relative to a fixed anchor.
struct VectorsPlace {
    kind: &'static str,
    rel: Option<String>,
}

fn slash_path(path: &Path) -> String {
    path.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// The anchor `vectors` lies under: `<cwd>/node_modules` by its real path (a linked package whose real path is
/// elsewhere, or a `node_modules` higher up, is outside), or the default sidecar store `~/.almadar/sidecars` when
/// `cache` is that directory.
fn vectors_place(vectors: &Path, cwd: &Path, cache: &Path) -> VectorsPlace {
    let outside = VectorsPlace { kind: "outside", rel: None };
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home_store = orbital_core::behavior_packages::user_home_dir().map(|home| home.join(".almadar").join("sidecars"));
    if home_store.is_some_and(|store| real(&store) == real(cache)) {
        if let Ok(rel) = real(vectors).strip_prefix(real(cache)) {
            return VectorsPlace { kind: "sidecars", rel: Some(slash_path(rel)) };
        }
    }
    match real(vectors).strip_prefix(real(&cwd.join("node_modules"))) {
        Ok(rel) => VectorsPlace { kind: "node-modules", rel: Some(slash_path(rel)) },
        Err(_) => outside,
    }
}

/// The readable path of the package's `orb.vectors` snapshot: a package file as-is, a lock-resolved one from the cache,
/// downloaded and verified first when absent. `None` when none is declared.
pub(crate) fn resolve_vectors(
    pkg: &orbital_core::behavior_packages::BehaviorPackage,
    fetcher: &dyn orbital_core::sidecar_store::SidecarFetcher,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(path) = &pkg.vectors else { return Ok(None) };
    match pkg.sidecars.iter().find(|s| &s.cache_path == path) {
        Some(sidecar) => orbital_core::sidecar_store::ensure_sidecar(&pkg.name, &pkg.version, sidecar, fetcher).map(Some).map_err(anyhow::Error::from),
        None => Ok(Some(path.clone())),
    }
}

/// The resolved program at `path` and each `uses lazy` behavior split off it, as `{ program, lazy: [{ orbital, program }] }`,
/// keys in declaration order; nothing is written, so a program with lazy behaviors or locales is not refused.
#[cfg(test)]
pub(crate) fn resolved_value(path: &Path, placements: bool) -> anyhow::Result<Value> {
    resolved_value_with(path, ReadFacts { placements, ..Default::default() })
}

/// The facts [`resolved_value_with`] answers beside the program.
#[derive(Default)]
pub(crate) struct ReadFacts<'a> {
    pub placements: bool,
    pub owners: bool,
    pub origin: bool,
    pub load_check: bool,
    pub hosts: bool,
    pub guests: bool,
    pub client_dropped: bool,
    pub guest_paths: &'a [GuestPath],
}

/// [`resolved_value`], with `owners`: the kernel's owners fact of the root program (`program/inputs { owners: true }`'s
/// shape, EXEC-CONC-10), from the program registered in a kernel of its own that runs nothing: no `INIT`, no `$MOUNT`,
/// no tick, no seed, no host ask. With `load_check`: `loadCheck: [{ program, findings }]`, the kernel's check at load
/// (EXEC-LOAD-3) of the root program and of each lazy one, every finding a validation error (`code`, `path`, `message`,
/// `entity?`, `field?`); nothing is registered. With `origin`: the root program's client origin table (`{ entries: [{ trait,
/// event, origin }] }`, the table the kernel's client gate reads, G-CROSS-959), from the same registered kernel.
pub(crate) fn resolved_value_with(path: &Path, facts: ReadFacts<'_>) -> anyhow::Result<Value> {
    let ReadFacts { placements, owners, origin, load_check, hosts, guests, client_dropped, guest_paths } = facts;
    use orbital_compiler::phases::lazy::resolved_value as canonical;
    use orbital_core::value_serialize::to_value;
    let (entry, lazy) = super::dev::resolved_with_lazy(path)?;
    let mut linked_root = entry.schema().clone();
    orbital_core_eval::link::link(&mut linked_root).map_err(|e| anyhow::anyhow!("program/read resolve: {e}"))?;
    let resolved = &linked_root;
    let linked_lazy = lazy
        .iter()
        .map(|child| {
            let mut schema = child.schema.clone();
            orbital_core_eval::link::link(&mut schema).map_err(|e| anyhow::anyhow!("program/read resolve: {e}"))?;
            Ok(schema)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let children = lazy
        .iter()
        .zip(&linked_lazy)
        .map(|(child, schema)| Ok((to_value(&child.orbital)?, canonical(schema).map_err(anyhow::Error::msg)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let program = canonical(resolved).map_err(anyhow::Error::msg)?;
    let schemas: Vec<&orbital_core::OrbitalSchema> = std::iter::once(resolved).chain(linked_lazy.iter()).collect();
    let programs: Vec<&Value> = std::iter::once(&program).chain(children.iter().map(|(_, child)| child)).collect();
    let placed = if placements { Some(effect_placements_value(&schemas, &programs)?) } else { None };
    let checked = if load_check {
        let checked = schemas
            .iter()
            .map(|schema| {
                let findings = to_value(&orbital_core::runtime::kernel::load_check::check(schema))?;
                Ok(Value::object(orbital_core::ValueMap::from_iter([
                    ("program".into(), Value::String(schema.name.clone().into())),
                    ("findings".into(), findings),
                ])))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Some(Value::array(checked))
    } else {
        None
    };
    let lazy = children
        .into_iter()
        .map(|(orbital, child)| Value::object(orbital_core::ValueMap::from_iter([("orbital".into(), orbital), ("program".into(), child)])))
        .collect::<Vec<_>>();
    let named_guests = if guests || !guest_paths.is_empty() { Some(guests_fact(path, resolved, &program, guests, guest_paths)?) } else { None };
    let dropped = client_dropped.then(|| client_dropped_fact(&program)).transpose()?;
    let hosts_orbitals = hosts.then(|| program.get("orbitals").cloned().unwrap_or_else(|| Value::array(Vec::new())));
    let mut answer = orbital_core::ValueMap::from_iter([("program".into(), program), ("lazy".into(), Value::array(lazy))]);
    if let Some(placed) = placed {
        answer.insert("placements".into(), placed);
    }
    if owners || origin {
        let kernel = registered_kernel(resolved.clone()).map_err(|e| anyhow::anyhow!("Failed to register {}: {e}", path.display()))?;
        if owners {
            answer.insert("owners".into(), kernel.owners_fact());
        }
        if origin {
            answer.insert("origin".into(), kernel.client_origin_fact());
        }
    }
    if let Some(orbitals) = hosts_orbitals {
        let fact = shell_hosts_fact(resolved.hosts.as_deref(), &orbitals).map_err(anyhow::Error::msg)?;
        answer.insert("hosts".into(), to_value(&fact)?);
    }
    if let Some(named) = named_guests {
        answer.insert("guests".into(), named);
    }
    if let Some(dropped) = dropped {
        answer.insert("clientDropped".into(), dropped);
    }
    if let Some(checked) = checked {
        answer.insert("loadCheck".into(), checked);
    }
    Ok(Value::object(answer))
}

/// The `behavior/ref` specs a program names as literals, each once, in order of first appearance.
fn guest_specs(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            let items: &[Value] = items.as_boxed().unwrap_or_default();
            if let [Value::String(head), Value::String(spec)] = items {
                if *head == "behavior/ref" {
                    let spec = spec.to_string();
                    if !found.contains(&spec) {
                        found.push(spec);
                    }
                    return;
                }
            }
            for item in items {
                guest_specs(item, found);
            }
        }
        Value::Object(map) => map.values().for_each(|v| guest_specs(v, found)),
        _ => {}
    }
}

/// The env, net and fs grants of `schema`'s program, the three kinds `program/open` holds a guest to the opener's for.
fn guest_checked_grants(schema: &orbital_core::OrbitalSchema) -> orbital_core::runtime::os_grants::OsGrants {
    let all = schema.program_os_grants();
    orbital_core::runtime::os_grants::OsGrants { fs: all.fs, exec: all.exec, net: all.net, env: all.env, ..Default::default() }
}

/// A release the opener would open (G-CROSS-1096) and the `env` names the open passes it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuestPath {
    pub path: String,
    pub env: Vec<String>,
}

/// The hosts-style `guests` fact (G-CROSS-709): every guest the program names with `(behavior/ref "<spec>")`, the env, net, fs and exec
/// its program declares, and what of those (env, net, fs and exec) the opener's own grants do not cover (the kernel's `covers` check). Each of
/// `paths` (a release the opener would open, G-CROSS-1096) is answered after them by the same check, its path as `spec`;
/// `found` is false, with nothing declared or missing, when no file is at the path.
fn guests_fact(path: &Path, opener: &orbital_core::OrbitalSchema, program: &Value, named: bool, paths: &[GuestPath]) -> anyhow::Result<Value> {
    use orbital_core::value_serialize::to_value;
    let mut specs = Vec::new();
    if named {
        guest_specs(program, &mut specs);
    }
    let held = guest_checked_grants(opener);
    let opened = opener.program_os_grants();
    let row = |spec: String, found: bool, guest: orbital_core::runtime::os_grants::OsGrants, refusals: Option<Vec<String>>| -> anyhow::Result<Value> {
        let missing = refusals.unwrap_or_else(|| orbital_core::runtime::os_grants::covers(&held, &guest).err().unwrap_or_default());
        Ok(Value::object(orbital_core::ValueMap::from_iter([
            ("spec".into(), Value::String(spec.into())),
            ("found".into(), Value::Bool(found)),
            ("grants".into(), to_value(&guest)?),
            ("missing".into(), to_value(&missing)?),
        ])))
    };
    let mut rows = specs
        .into_iter()
        .map(|spec| {
            let source = match spec.strip_prefix("./") {
                Some(relative) => {
                    let base = path.parent().unwrap_or_else(|| Path::new("")).join(relative);
                    [base.with_extension("lolo"), base.with_extension("orb")]
                        .into_iter()
                        .find(|candidate| candidate.is_file())
                        .ok_or_else(|| anyhow::anyhow!("the guest {spec} is not a file beside {}", path.display()))?
                }
                None => reflect::behavior_source_path(&spec)?,
            };
            row(spec, true, guest_checked_grants(crate::commands::dev::resolved_file(&source)?.schema()), None)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    for GuestPath { path: guest, env } in paths {
        let names: Vec<&str> = env.iter().map(String::as_str).collect();
        let refused = orbital_core::runtime::os_grants::open_refusals(&opened, None, &names);
        let source = Path::new(guest);
        anyhow::ensure!(source.is_absolute(), "guestPaths names {guest}, which is not an absolute path");
        if !source.exists() {
            rows.push(row(guest.clone(), false, Default::default(), Some(Vec::new()))?);
            continue;
        }
        let schema = crate::commands::dev::resolved_file(source).map_err(|e| anyhow::anyhow!("the guest {guest} does not read: {e}"))?;
        rows.push(row(guest.clone(), true, schema.schema().program_os_grants(), Some(refused))?);
    }
    Ok(Value::array(rows))
}

/// The hosts fact of a program (G-CROSS-805): its header's target hosts against the shells' generated host-ask and pattern tables.
fn shell_hosts_fact(targets: Option<&[orbital_core::client_hosts::ClientHost]>, orbitals: &Value) -> Result<orbital_core::client_hosts::HostsFact, String> {
    use orbital_core::client_hosts::{client_host_asks, hosts_fact_with_patterns, installed_patterns, HostAskTable, PatternTable};
    const ASKS: [&str; 6] = [
        include_str!("../../../orbital-shell-typescript/renderers/web/host-asks.json"),
        include_str!("../../../orbital-shell-typescript/hosts/chrome/host-asks.json"),
        include_str!("../../../orbital-shell-rust/renderers/dioxus/host-asks.json"),
        include_str!("../../../orbital-shell-android/renderers/native/host-asks.json"),
        include_str!("../../../orbital-shell-ios/renderers/native/host-asks.json"),
        include_str!("../../../orbital-shell-rust/renderers/tui/host-asks.json"),
    ];
    const PATTERNS: [&str; 6] = [
        include_str!("../../../orbital-shell-typescript/renderers/web/patterns.json"),
        include_str!("../../../orbital-shell-typescript/hosts/chrome/patterns.json"),
        include_str!("../../../orbital-shell-rust/renderers/dioxus/patterns.json"),
        include_str!("../../../orbital-shell-android/renderers/native/patterns.json"),
        include_str!("../../../orbital-shell-ios/renderers/native/patterns.json"),
        include_str!("../../../orbital-shell-rust/renderers/tui/patterns.json"),
    ];
    let asks = client_host_asks().map_err(|e| e.to_string())?;
    let tables = ASKS.iter().map(|text| serde_json::from_str::<HostAskTable>(text).map_err(|e| format!("host-asks.json: {e}"))).collect::<Result<Vec<_>, _>>()?;
    let pattern_tables = PATTERNS.iter().map(|text| serde_json::from_str::<PatternTable>(text).map_err(|e| format!("patterns.json: {e}"))).collect::<Result<Vec<_>, _>>()?;
    Ok(hosts_fact_with_patterns(targets, orbitals, &tables, &asks, &pattern_tables, &installed_patterns()))
}

/// Every trait a page of the program lists that the client program drops with its orbital: `[{ page, orbital, trait }]`,
/// from `runs_on::client_program` itself, so the build the client gets and the check agree.
fn client_dropped_fact(program: &Value) -> serde_json::Result<Value> {
    let kept = orbital_core::effects::runs_on::client_program(program.clone())?;
    let names = |orbitals: Option<&Value>| -> std::collections::BTreeSet<String> {
        orbitals
            .and_then(Value::as_boxed_list)
            .into_iter()
            .flatten()
            .filter_map(|o| o.get("traits").and_then(Value::as_boxed_list))
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
            .collect()
    };
    let surviving = names(kept.get("orbitals"));
    let mut owner_of = std::collections::BTreeMap::new();
    for orbital in program.get("orbitals").and_then(Value::as_boxed_list).into_iter().flatten() {
        let orbital_name = orbital.get("name").and_then(Value::as_str).unwrap_or_default();
        for name in names(Some(&Value::array(vec![orbital.clone()]))) {
            owner_of.insert(name, orbital_name.to_string());
        }
    }
    let mut dropped = Vec::new();
    for orbital in kept.get("orbitals").and_then(Value::as_boxed_list).into_iter().flatten() {
        for page in orbital.get("pages").and_then(Value::as_boxed_list).into_iter().flatten() {
            for reference in page.get("traits").and_then(Value::as_boxed_list).into_iter().flatten() {
                let Some(name) = reference.get("ref").and_then(Value::as_str) else { continue };
                if surviving.contains(name) {
                    continue;
                }
                if let Some(owner) = owner_of.get(name) {
                    dropped.push(Value::object(orbital_core::ValueMap::from_iter([
                        ("page".into(), page.get("name").cloned().unwrap_or(Value::Null)),
                        ("orbital".into(), Value::String(owner.clone().into())),
                        ("trait".into(), Value::String(name.to_string().into())),
                    ])));
                }
            }
        }
    }
    Ok(Value::array(dropped))
}

/// The owners fact of `schema` as the kernel computes it, from a kernel the program is only registered in.
#[cfg(test)]
pub(crate) fn owners_fact_of(schema: orbital_core::OrbitalSchema) -> Result<Value, orbital_core::runtime::KernelError> {
    registered_kernel(schema).map(|kernel| kernel.owners_fact())
}

/// A kernel `schema` is only registered in: nothing of it runs, nothing is asked of a host.
fn registered_kernel(schema: orbital_core::OrbitalSchema) -> Result<std::sync::Arc<orbital_core::runtime::RuntimeKernel>, orbital_core::runtime::KernelError> {
    use orbital_core::runtime::{EntitySource, InMemoryEntityCache, RuntimeKernel};
    let kernel = RuntimeKernel::new(
        orbital_core::RuntimeEnvironment::Server,
        std::sync::Arc::new(InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
        { let mut c = orbital_core::KernelConfig::new(orbital_core::runtime::config::HostScheduler::CallingThread); c.load_check = orbital_core::runtime::config::LoadCheck::Report; c.halves = orbital_core::runtime::config::ProgramHalves::Whole; c },
    );
    kernel.register_schema(schema)?;
    Ok(kernel)
}

/// Where the kernel runs each call of `programs` (the root and each lazy child) that its registry site puts on the server
/// but the kernel places elsewhere, keyed by the call's `value/key` (`runs_on::effect_placements`), with every
/// program's entities as the residence the runtime kernel reads.
fn effect_placements_value(schemas: &[&orbital_core::OrbitalSchema], programs: &[&Value]) -> anyhow::Result<Value> {
    use orbital_core::effects::runs_on::{effect_placements, Residence};
    use orbital_core::schema::EntityRef;
    let residence = Residence::of_entities(schemas.iter().flat_map(|schema| schema.orbitals.iter()).flat_map(|o| {
        o.entity_refs().filter_map(|e| match e {
            EntityRef::Inline(def) => Some(def),
            _ => None,
        })
    }));
    let residence = schemas
        .iter()
        .try_fold(residence, |residence, schema| residence.with_metadata_operator_sites(schema.metadata.as_ref().and_then(|metadata| metadata.operator_sites.as_ref())))
        .map_err(anyhow::Error::msg)?;
    let mut placed = std::collections::BTreeMap::new();
    for program in programs {
        placed.extend(effect_placements(program, &residence).map_err(anyhow::Error::msg)?);
    }
    Ok(Value::object(placed.into_iter().map(|(key, site)| (key.into(), Value::string(site.as_str()))).collect::<orbital_core::ValueMap>()))
}

/// [`resolved_value`] typed, for a host that opens the program: the resolved program at the absolute `path` and each
/// lazy program under the file (`orbRef`) its lazy page names.
pub(crate) fn resolved_program(path: &Path) -> anyhow::Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>)> {
    anyhow::ensure!(path.is_absolute(), "`path` is the program's absolute path, not {}", path.display());
    let (entry, lazy) = super::dev::resolved_with_lazy(path)?;
    let program = match std::sync::Arc::try_unwrap(entry) {
        Ok(entry) => entry.into_schema(),
        Err(held) => held.schema().clone(),
    };
    let lazy = lazy.into_iter().map(|child| (child.orb_ref, child.schema)).collect();
    Ok((program, lazy))
}

/// The program at `path` as it reads before resolution, and every trait and orbital reference its resolution resolves,
/// each naming the upstream declaration it resolved to inside its imported file's orbitals, held once per file
/// (`program/read { references: true }`).
fn referenced_program(path: &Path) -> anyhow::Result<(Value, Option<super::dev::ResolvedReferences>)> {
    let schema = parsed(path)?;
    let unresolved = orbital_core::value_serialize::to_canonical_value(&schema).map_err(|e| anyhow::anyhow!("Failed to serialize {}: {}", path.display(), e))?;
    let entry = super::dev::resolved_file_with_references(path).map_err(|e| anyhow::anyhow!("Failed to resolve {}: {e}", path.display()))?;
    Ok((unresolved, entry.references().cloned()))
}

/// What reading the program at `path` as resolved answers (`program/read { resolve }`).
pub(crate) struct ResolvedRead {
    pub(crate) text: String,
    /// The source carried the `resolved` stamp when it was loaded (EXEC-LOAD-1).
    pub(crate) loaded_resolved: bool,
    /// Where the resolved program lives on disk: the source when it was already resolved, `output` when it was
    /// resolved and written; absent when it was resolved in memory only.
    pub(crate) program_path: Option<PathBuf>,
}

/// The program at `path` resolved whole: its orbitals and those of every `uses lazy` behavior split off it (G-CROSS-732
/// resolves whole, then splits lazy out, so what checks the program's wiring sees both). Each lazy orbital's own grants and
/// calls count as the program's.
fn resolved_whole(path: &Path) -> anyhow::Result<orbital_core::OrbitalSchema> {
    fn orbitals_of(lazy: &[orbital_compiler::phases::lazy::ResolvedLazy], into: &mut Vec<orbital_core::schema::Orbital>) {
        for child in lazy {
            into.extend(child.schema.orbitals.iter().cloned());
            orbitals_of(&child.lazy, into);
        }
    }
    let (entry, lazy) = super::dev::resolved_with_lazy(path)?;
    let mut whole = entry.schema().clone();
    orbitals_of(&lazy, &mut whole.orbitals);
    Ok(whole)
}

/// `orb resolve`: the text of the program at `path` resolved (carrying its messages), written to `output` with its lazy children.
/// A resolved source is answered as it was read and never written out again (EXEC-LOAD-1).
pub(crate) fn resolved_read(path: &Path, output: Option<&Path>) -> anyhow::Result<ResolvedRead> {
    use crate::utils::{detect_syntax, InputSyntax};
    #[derive(serde::Deserialize)]
    struct Stamp {
        resolved: Option<orbital_core::schema::ResolvedMark>,
    }
    let content = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path.display(), e))?;
    let mark = match detect_syntax(&content) {
        InputSyntax::OrbJson => orbital_core::json_value::program_from_json::<Stamp>(content.as_bytes())
            .map_err(|e| anyhow::anyhow!("Failed to read the resolved stamp of {}: {}", path.display(), e))?
            .resolved,
        InputSyntax::Lolo => None,
    };
    if let Some(mark) = mark {
        orbital_compiler::phases::check_resolved_mark(&mark, path.display().to_string())
            .map_err(|e| anyhow::anyhow!("Failed to resolve {}: {}", path.display(), e))?;
        return Ok(ResolvedRead { text: content, loaded_resolved: true, program_path: Some(path.to_path_buf()) });
    }
    drop(content);
    let entry = super::dev::resolved_file(path)?;
    let mut linked_root = entry.schema().clone();
    orbital_core_eval::link::link(&mut linked_root).map_err(|e| anyhow::anyhow!("program/read resolve: {e}"))?;
    let text = orbital_compiler::phases::lazy::resolved_json(&linked_root).map_err(anyhow::Error::msg)?;
    match output {
        Some(out) => {
            std::fs::write(out, &text).map_err(|e| anyhow::anyhow!("Failed to write {}: {}", out.display(), e))?;
            let (_, mut lazy) = super::dev::resolved_with_lazy(path)?;
            link_lazy_tree(&mut lazy)?;
            orbital_compiler::phases::lazy::write_resolved_lazy(out.parent().unwrap_or(Path::new(".")), &lazy)
                .map_err(|e| anyhow::anyhow!("Failed to write lazy behaviors beside {}: {}", out.display(), e))?;
        }
        None if entry.has_lazy() => anyhow::bail!(
            "{} imports {} behavior(s) with `uses lazy`; each resolves to its own .orb — pass --output so they can be written beside it",
            path.display(),
            entry.lazy_len()
        ),
        None => {}
    }
    Ok(ResolvedRead { text, loaded_resolved: false, program_path: output.map(Path::to_path_buf) })
}

pub(super) fn link_lazy_tree(lazy: &mut [orbital_compiler::phases::lazy::ResolvedLazy]) -> anyhow::Result<()> {
    for child in lazy {
        orbital_core_eval::link::link(&mut child.schema).map_err(|e| anyhow::anyhow!("program/read resolve: {e}"))?;
        link_lazy_tree(&mut child.lazy)?;
    }
    Ok(())
}

fn to_json(value: &Value) -> serde_json::Value {
    orbital_core::json_value::value_to_json(value)
}

/// A whole program is read or composed as several transient forms; give their freed pages back before the next step
/// holds its own, so the process peaks at the largest step and not at the sum of the pages the steps left mapped.
fn release_transients() {
    orbital_core::runtime::memory_release::release_freed_memory();
}

fn serialized<T: serde::Serialize + ?Sized>(value: &T) -> Result<Value, SubstrateFailure> {
    orbital_core::value_serialize::to_value(value).map_err(|e| failure(e.to_string()))
}

fn from_json(value: serde_json::Value) -> Result<Value, SubstrateFailure> {
    orbital_core::json_value::from_json_value(&value).map_err(|e| failure(e.to_string()))
}

/// The `program/read` modes `inspection` turns on, in the order they are documented.
fn read_modes(inspection: &ProgramReadInspection) -> Vec<&'static str> {
    [
        ("stamp", inspection.stamp),
        ("inspect", inspection.inspect),
        ("loaded", inspection.loaded),
        ("embeds", inspection.embeds),
        ("resolve", inspection.resolve),
        ("references", inspection.references),
        ("findings", inspection.findings),
    ]
    .into_iter()
    .filter(|(_, on)| *on == Some(true))
    .map(|(mode, _)| mode)
    .collect()
}

fn refused(error: OptionError) -> SubstrateFailure {
    failure(error.to_string())
}

/// `path` as an absolute path, or the refusal naming the `form` that needs it.
fn absolute_path(op: &str, path: Option<&str>, form: &str) -> Result<PathBuf, SubstrateFailure> {
    path.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| failure(format!("{op}: `{form}` needs the program's absolute `path`")))
}

/// A boolean option of an op's options argument; absent or not a boolean is `None`.
fn option_flag(options: Option<&Value>, key: &str) -> Option<bool> {
    options
        .map(to_json)
        .and_then(|o| o.get(key).and_then(serde_json::Value::as_bool))
}

/// An op's options object: typed reads by key, and a refusal of any key the op's form does not take.
struct Options<'a> {
    op: &'a str,
    map: &'a serde_json::Map<String, serde_json::Value>,
}

impl<'a> Options<'a> {
    fn of(op: &'a str, value: &'a serde_json::Value) -> Result<Self, SubstrateFailure> {
        value
            .as_object()
            .map(|map| Self { op, map })
            .ok_or_else(|| failure(format!("{op}: options must be an object")))
    }

    fn only(&self, form: &str, keys: &[&str]) -> Result<(), SubstrateFailure> {
        match self.map.keys().find(|k| !keys.contains(&k.as_str())) {
            Some(other) => Err(failure(format!("{}: unsupported option \"{other}\" with `{form}`", self.op))),
            None => Ok(()),
        }
    }

    fn text(&self, key: &str) -> Result<Option<String>, SubstrateFailure> {
        match self.map.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(failure(format!("{}: `{key}` must be text", self.op))),
        }
    }

    fn flag(&self, key: &str) -> Result<bool, SubstrateFailure> {
        match self.map.get(key) {
            None | Some(serde_json::Value::Null) => Ok(false),
            Some(serde_json::Value::Bool(b)) => Ok(*b),
            Some(_) => Err(failure(format!("{}: `{key}` must be a boolean", self.op))),
        }
    }

    fn number(&self, key: &str) -> Result<Option<u64>, SubstrateFailure> {
        match self.map.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| failure(format!("{}: `{key}` must be a whole number", self.op))),
        }
    }

    fn path(&self, key: &str) -> Result<Option<PathBuf>, SubstrateFailure> {
        Ok(self.text(key)?.map(PathBuf::from))
    }

    fn absolute(&self, key: &str, form: &str) -> Result<PathBuf, SubstrateFailure> {
        self.path(key)?
            .filter(|p| p.is_absolute())
            .ok_or_else(|| failure(format!("{}: `{form}` needs the program's absolute `{key}`", self.op)))
    }

    fn choice<T: clap::ValueEnum>(&self, key: &str) -> Result<Option<T>, SubstrateFailure> {
        self.text(key)?
            .map(|name| {
                T::from_str(&name, false)
                    .map_err(|_| failure(format!("{}: `{key}` \"{name}\" is not one of the accepted values", self.op)))
            })
            .transpose()
    }
}

fn has_option(options: Option<&Value>, key: &str) -> bool {
    options
        .map(to_json)
        .is_some_and(|o| o.get(key).is_some_and(|v| !v.is_null()))
}

/// `program/print`'s `{ source, node | nodes }` options: format authored `.lolo` text (comments
/// kept, as `orb format`) instead of the quoted program, whole or at a node path.
struct PrintSource {
    source: String,
    node: Option<String>,
    nodes: Option<String>,
}

impl PrintSource {
    fn of(options: Option<&Value>) -> Result<Option<Self>, SubstrateFailure> {
        let Some(options) = options.map(to_json) else { return Ok(None) };
        let text = |key: &str| -> Result<Option<String>, SubstrateFailure> {
            match options.get(key) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(failure(format!("program/print: `{key}` must be text"))),
            }
        };
        let (node, nodes) = (text("node")?, text("nodes")?);
        let Some(source) = text("source")? else {
            return match node.or(nodes) {
                Some(_) => Err(failure("program/print: `node` and `nodes` read the authored `source`, which is missing")),
                None => Ok(None),
            };
        };
        if node.is_some() && nodes.is_some() {
            return Err(failure("program/print: give `node` or `nodes`, not both"));
        }
        Ok(Some(PrintSource { source, node, nodes }))
    }

    fn print(self) -> Result<Value, SubstrateFailure> {
        let at = |path: &str| -> Result<Vec<String>, SubstrateFailure> {
            let program = orbital_lolo::parse_str(&self.source).map_err(|e| failure(format!("program/print: parse error: {e:?}")))?;
            orbital_lolo::format_path(&program, path).map_err(|e| failure(format!("program/print: {e}")))
        };
        match (&self.node, &self.nodes) {
            (Some(path), _) if path.contains("[*]") => Err(failure("program/print: `node` names one construct; use `nodes` for a `[*]` path")),
            (Some(path), _) => Ok(Value::string(at(path)?.remove(0))),
            (None, Some(path)) => from_json(serde_json::Value::from(at(path)?)),
            (None, None) => formatted_text(&self.source, "source")
                .map(Value::string)
                .map_err(|e| failure(format!("program/print: {e}"))),
        }
    }
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(prefix: &str) -> Result<Self, SubstrateFailure> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| failure(e.to_string()))?;
        Ok(Self(dir))
    }

    fn write(&self, name: &str, content: &str) -> Result<PathBuf, SubstrateFailure> {
        let path = self.0.join(name);
        std::fs::write(&path, content).map_err(|e| failure(e.to_string()))?;
        Ok(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn program_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A program argument: an object with a `name` and `orbitals`, every orbital value in it standing for its import
/// orbital (as `@almadar/core` `parseProgram` reads a program held as data).
fn program_value_arg(op: &str, value: Option<&Value>) -> Result<Value, SubstrateFailure> {
    match value {
        Some(program @ Value::Object(map))
            if map.get("name").is_some_and(Value::is_string) && map.contains_key("orbitals") =>
        {
            orbital_core::schema::behavior_value::into_program_with_orbital_imports(program.clone())
                .map_err(|e| failure(format!("{op}: {e}")))
        }
        _ => Err(failure(format!("{op}: not a program"))),
    }
}

fn program_arg(op: &str, value: Option<&Value>) -> Result<serde_json::Value, SubstrateFailure> {
    program_value_arg(op, value).map(|program| to_json(&program))
}

/// A program stamped (ids minted against `prior`) and validated: the findings, and the stamped program text when
/// stamping succeeded.
struct Checked {
    valid: bool,
    errors: Vec<serde_json::Value>,
    warnings: Vec<serde_json::Value>,
    stamped: Option<String>,
}

fn stamp_and_validate(
    op: &str,
    program: &serde_json::Value,
    prior: Option<&serde_json::Value>,
) -> Result<Checked, SubstrateFailure> {
    let name = program
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let issue =
        |code: &str, message: String| serde_json::json!({ "code": code, "message": message });
    let refused = |error: serde_json::Value| Checked {
        valid: false,
        errors: vec![error],
        warnings: Vec::new(),
        stamped: None,
    };
    if !program_name_ok(&name) {
        return Ok(refused(issue(
            "PROGRAM_NAME_INVALID",
            format!("program name \"{name}\" is not a file name"),
        )));
    }
    let scratch = Scratch::new("almadar-validate")?;
    let input = scratch.write(&format!("{name}.orb"), &program.to_string())?;
    let prior_path = prior
        .map(|p| scratch.write("prior.orb", &p.to_string()))
        .transpose()?;
    let stamped_both = stamped_schema(&input, prior_path.as_deref(), None).and_then(|schema| {
        let document = orbital_core::json_value::program_document(&schema).map_err(|e| anyhow::anyhow!("Failed to write stamped schema: {e}"))?;
        Ok((stamped_text(&schema)?, document))
    });
    let (stamped_text, stamped_document) = match stamped_both {
        Ok(both) => both,
        Err(e) => return Ok(refused(issue("PROGRAM_STAMP_FAILED", e.to_string()))),
    };
    let stamped = scratch.write(&format!("{name}.stamped.orb"), &stamped_document)?;
    let report =
        crate::utils::validation::validation_report(&stamped, None, None, true, &[])
            .map_err(|e| failure(format!("{op}: {e}")))?;
    let report = serde_json::to_value(&report).map_err(|e| failure(e.to_string()))?;
    let (errors, warnings) = (issues(&report, "errors"), issues(&report, "warnings"));
    let valid = report
        .get("valid")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        && errors.is_empty()
        && warnings.is_empty();
    Ok(Checked {
        valid,
        errors,
        warnings,
        stamped: Some(stamped_text),
    })
}

/// The issues of a validation report, as the `{ code, message, path?, line?, column? }` findings both hosts answer.
/// The shell's prebuilt web client copied to `<output>/web-client` with the program's runtime files (the client-mode
/// `packages/client/public`) laid over it: the folder `orb serve` serves, its pages naming the shell at the site root. With a
/// `shell_origin` (where shell builds are published), the shell's folders go to `<output>/web-shell/<build>/` instead, the
/// build named by their content, and only its top-level files are written beside the runtime files, each page naming
/// `<origin>/<build>/`: the page loads the shell from there and fetches `client.json` and the program from its own origin.
fn copy_web_client(built: Option<&Path>, output: &Path, shell_origin: Option<&str>) -> Result<PathBuf, SubstrateFailure> {
    let built = built.ok_or_else(|| {
        failure("program/eval: the typescript shell ships no prebuilt web client: run `orb update` (in a shell checkout, build it with `node tooling/scripts/build-web-client.mjs`)")
    })?;
    if !built.join("index.html").is_file() {
        return Err(failure(format!("program/eval: {} holds no index.html: it is not a built web client", built.display())));
    }
    // The shell's folders are hard links of the installed build (`link`); the program's own files are copies, so laying
    // them over a linked file never writes through to the installed one.
    fn copy(from: &Path, to: &Path, link: bool) -> std::io::Result<()> {
        use orbital_core::shell_protocol::{copy_replacing, link_or_copy};
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy(&entry.path(), &target, link)?;
            } else if link {
                link_or_copy(&entry.path(), &target)?;
            } else {
                copy_replacing(&entry.path(), &target)?;
            }
        }
        Ok(())
    }
    fn lay_out(from: &Path, to: &Path, origin: Option<&str>, shell_dir: Option<&Path>) -> Result<(), String> {
        std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
        for entry in std::fs::read_dir(from).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                copy(&entry.path(), &shell_dir.unwrap_or(to).join(&name), true).map_err(|e| e.to_string())?;
            } else if entry.path().extension().is_some_and(|ext| ext == "html") {
                let html = std::fs::read_to_string(entry.path()).map_err(|e| format!("{}: {e}", entry.path().display()))?;
                let html = match origin {
                    Some(origin) => html_naming_shell_origin(&html, origin).map_err(|e| format!("{}: {e}", entry.path().display()))?,
                    None => html_naming_shell_origin_unchecked(&html, "/"),
                };
                std::fs::write(to.join(&name), html).map_err(|e| e.to_string())?;
            } else {
                std::fs::copy(entry.path(), to.join(&name)).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
    let public = output.join("packages/client/public");
    if !public.join("client.json").is_file() {
        return Err(failure("program/eval: the client-mode generate wrote no client.json for the web client to read: generate with `mode: client`"));
    }
    let target = output.join("web-client");
    let shells = output.join("web-shell");
    let origin = shell_origin.map(shell_origin_prefix).transpose()?;
    let clear = |dir: &Path| if dir.exists() { std::fs::remove_dir_all(dir) } else { Ok(()) };
    let copied = clear(&target)
        .and_then(|()| clear(&shells))
        .map_err(|e| e.to_string())
        .and_then(|()| match &origin {
            Some(origin) => {
                let build = shell_build(built)?;
                lay_out(built, &target, Some(&format!("{origin}{build}/")), Some(&shells.join(&build)))
            }
            None => lay_out(built, &target, None, None),
        })
        .and_then(|()| copy(&public, &target, false).map_err(|e| e.to_string()))
        .and_then(|()| page_with_declared_loader(&target));
    copied.map_err(|e| failure(format!("program/eval: laying out the web client in {}: {e}", target.display())))?;
    Ok(target)
}

/// The `loading-state` (`untilReady`) a trait's INIT renders, as the trait `{ trait, initial state }` that declares it. Reads the
/// program as it is held: only an INIT transition's effects are written out to look inside them (G-ORBITAL-CORE-376).
fn declared_loader_trait(schema: &orbital_core::OrbitalSchema) -> Option<(String, String)> {
    fn is_loader(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Object(o) => {
                (o.get("type").and_then(serde_json::Value::as_str) == Some("loading-state") && o.get("untilReady") == Some(&serde_json::Value::Bool(true)))
                    || o.values().any(is_loader)
            }
            serde_json::Value::Array(a) => a.iter().any(is_loader),
            _ => false,
        }
    }
    schema.orbitals.iter().flat_map(|o| o.traits.iter()).find_map(|t| {
        let orbital_core::schema::TraitReference::Inline(def) = t else { return None };
        let machine = &def.state_machine;
        let declares = machine
            .transitions
            .iter()
            .any(|tr| tr.event == "INIT" && tr.effects.as_ref().is_some_and(|effects| serde_json::to_value(effects).is_ok_and(|v| is_loader(&v))));
        let initial = machine.states.iter().find(|s| s.is_initial == Some(true))?;
        declares.then(|| (def.name.clone(), initial.name.to_string()))
    })
}

/// The program's declared boot loader (G-CROSS-1056), written as `packages/client/public/boot-loader.html` before the web
/// client is copied: the kernel evaluates the loader trait's INIT render (messages in the program's default locale), and
/// the shell's `boot-loader.mjs` only draws what it resolved. A program that declares no loader gets no file.
fn write_declared_boot_loader(path: &Path, source: &Path, output: &Path, web_client: Option<&Path>) -> Result<(), SubstrateFailure> {
    let op = "program/eval";
    let schema = resolve_with_step_config_at(path, source, &[]).map_err(|e| failure(format!("{op}: the declared boot loader: {e}")))?;
    if let Some(name) = schema.site.as_ref().and_then(|s| s.name.as_deref()) {
        let public = output.join("packages/client/public");
        std::fs::create_dir_all(&public).map_err(|e| failure(format!("{op}: the declared title: {e}")))?;
        std::fs::write(public.join("boot-title.txt"), name).map_err(|e| failure(format!("{op}: the declared title: {e}")))?;
    }
    let mut linked = schema.clone();
    orbital_core_eval::link::link(&mut linked).map_err(|e| failure(format!("{op}: the declared boot loader: {e}")))?;
    let Some((trait_name, initial)) = declared_loader_trait(&linked) else { return Ok(()) };
    let locale = schema.locales.as_ref().and_then(|l| l.first()).map(orbital_core::schema::NonEmptyText::as_str);
    let target = crate::utils::desktop::target().map_err(|e| failure(format!("{op}: the declared boot loader: {e}")))?;
    let slots = orbital_core::client::render_probe::played_render_facts(
        &schema,
        orbital_core::client::render_probe::PlayedRequest {
            trait_name: &trait_name,
            from: &initial,
            event: "INIT",
            payload: orbital_core::Value::Null,
            seed: orbital_core::client::render_probe::StepSeed { locale, ..Default::default() },
        },
        &target,
        true,
        |s, _| orbital_core::client::render_probe::probe_kernel(s),
    )
    .map_err(|e| failure(format!("{op}: the declared boot loader {trait_name}: {e}")))?;
    let props = slots
        .iter()
        .filter(|s| s.source_trait == trait_name)
        .filter_map(|s| s.props.as_ref())
        .find(|p| p.get("type").and_then(serde_json::Value::as_str) == Some("loading-state") && p.get("untilReady") == Some(&serde_json::Value::Bool(true)))
        .ok_or_else(|| failure(format!("{op}: the boot loader trait {trait_name} rendered no loading-state untilReady on INIT")))?;
    let script = web_client
        .map(|dir| dir.join("boot-loader.mjs"))
        .filter(|file| file.is_file())
        .ok_or_else(|| failure(format!("{op}: the declared boot loader needs the shell's shipped boot-loader.mjs, which this web client does not hold: rebuild it with `build-web-client.mjs`")))?;
    let scratch = Scratch::new("almadar-boot-loader")?;
    let props_file = scratch.write("loader.json", &props.to_string())?;
    let public = output.join("packages/client/public");
    let ran = std::process::Command::new("node")
        .arg(&script)
        .arg("--props")
        .arg(&props_file)
        .arg("--out")
        .arg(&public)
        .output()
        .map_err(|e| failure(format!("{op}: the declared boot loader: running node: {e}")))?;
    if !ran.status.success() {
        return Err(failure(format!("{op}: the declared boot loader: {}", String::from_utf8_lossy(&ran.stderr).trim())));
    }
    Ok(())
}

/// The program's declared boot loader (`boot-loader.html`, drawn by the shell's own LoadingState) and declared title
/// (`boot-title.txt`, its `site.name`), written beside its runtime files, are put into the pages of the web client, so the
/// box's first byte already paints the loader under the program's own title (G-CROSS-1056). The loader goes into the pages
/// that mount the client (they hold its root element); a page that mounts nothing, such as `native-sign-in.html`, has no
/// client to lift it and keeps its body. A declared loader that no page took is refused. A program that declares neither
/// has no such files and its pages stay as built. The theme's font preloads (`font-preload.html`) go into the head of
/// the same mounting pages.
fn page_with_declared_loader(target: &Path) -> Result<(), String> {
    let preload_file = target.join("font-preload.html");
    let loader_file = target.join("boot-loader.html");
    let title_file = target.join("boot-title.txt");
    let read = |file: &Path| -> Result<Option<String>, String> {
        file.is_file().then(|| std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))).transpose()
    };
    let (loader, title) = (read(&loader_file)?, read(&title_file)?);
    let preload = read(&preload_file)?.filter(|links| !links.is_empty());
    if loader.is_none() && title.is_none() && preload.is_none() {
        return Ok(());
    }
    let mut took = 0;
    let mut preloaded = 0;
    for entry in std::fs::read_dir(target).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|ext| ext == "html") && path != loader_file && path != preload_file {
            let mut page = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if let Some(title) = &title {
                page = html_with_declared_title(&page, title.trim());
            }
            if let Some(links) = preload.as_ref().filter(|_| page.contains(CLIENT_ROOT)) {
                let at = page.find("</head>").ok_or_else(|| format!("{}: no </head> to put the font preloads before", path.display()))?;
                page.insert_str(at, links);
                preloaded += 1;
            }
            if let Some(loader) = loader.as_ref().filter(|_| page.contains(CLIENT_ROOT)) {
                page = html_with_declared_loader(&page, loader).map_err(|e| format!("{}: {e}", path.display()))?;
                took += 1;
            }
            std::fs::write(&path, page).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    if loader.is_some() && took == 0 {
        return Err(format!("{}: no page holds {CLIENT_ROOT} to put the declared loader before", target.display()));
    }
    if preload.is_some() && preloaded == 0 {
        return Err(format!("{}: no page holds {CLIENT_ROOT} to put the font preloads in", target.display()));
    }
    if title_file.is_file() {
        std::fs::remove_file(&title_file).map_err(|e| format!("{}: {e}", title_file.display()))?;
    }
    Ok(())
}

/// `html` with the text of its `<title>` replaced by the program's declared `title`.
fn html_with_declared_title(html: &str, title: &str) -> String {
    let (Some(open), Some(close)) = (html.find("<title>"), html.find("</title>")) else { return html.to_string() };
    let text = title.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("{}<title>{text}{}", &html[..open], &html[close..])
}

/// The element the web client mounts into: a page that holds it is one the client renders.
const CLIENT_ROOT: &str = "<div id=\"root\">";

/// `html` with `loader` just before its `<div id="root">`, outside the element the client mounts into, so the client's
/// first render leaves it standing until the live loader arrives.
fn html_with_declared_loader(html: &str, loader: &str) -> Result<String, String> {
    let at = html.find(CLIENT_ROOT).ok_or_else(|| format!("it has no {CLIENT_ROOT} to put the declared loader before"))?;
    Ok(format!("{}{}{}", &html[..at], loader.trim(), &html[at..]))
}

/// A shell build's name: the first 16 hex digits of the SHA-256 of every file under its folders (path, length, bytes, in
/// path order). Its top-level files are each app's own, so they do not name it.
fn shell_build(built: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    fn files(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = format!("{rel}{}", entry.file_name().to_string_lossy());
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                files(&entry.path(), &format!("{name}/"), out)?;
            } else if !rel.is_empty() {
                out.push((name, entry.path()));
            }
        }
        Ok(())
    }
    let mut all = Vec::new();
    files(built, "", &mut all)?;
    all.sort();
    let mut hash = Sha256::new();
    for (name, path) in all {
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    Ok(hash.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect())
}

/// Where shell builds are published, as `<origin>/`: an absolute http(s) URL.
fn shell_origin_prefix(origin: &str) -> Result<String, SubstrateFailure> {
    let rest = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"));
    match rest {
        Some(rest) if !rest.is_empty() && !rest.starts_with('/') && !origin.contains(['?', '#']) => {
            Ok(if origin.ends_with('/') { origin.to_string() } else { format!("{origin}/") })
        }
        _ => Err(failure(format!("program/eval: `shellOrigin` is where shell builds are published, an absolute http(s) URL, not {origin:?}"))),
    }
}

/// A built shell page with every `./` asset reference naming `origin`. A page built for the site root (`/assets/…`) cannot
/// be served from another origin, so it is refused: build the shell with `--base ./`.
fn html_naming_shell_origin(html: &str, origin: &str) -> Result<String, String> {
    for attribute in ["src", "href"] {
        let mut rest = html;
        while let Some(at) = rest.find(&format!("{attribute}=\"/")) {
            rest = &rest[at + attribute.len() + 2..];
            if !rest.starts_with("//") {
                return Err(format!("it names a root-absolute {attribute} ({}): the shell was not built with `--base ./`, so it cannot be served from another origin", rest.split('"').next().unwrap_or_default()));
            }
        }
    }
    Ok(html_naming_shell_origin_unchecked(html, origin))
}

fn html_naming_shell_origin_unchecked(html: &str, origin: &str) -> String {
    html.replace("src=\"./", &format!("src=\"{origin}")).replace("href=\"./", &format!("href=\"{origin}"))
}

/// `webClient` is the copied prebuilt web client, null when the generate asked for none.
/// A `program/eval { generate }` request, read and checked.
struct GenerateArgs {
    path: PathBuf,
    output: PathBuf,
    shell: crate::ShellType,
    mode: crate::ShellMode,
    frontend: Option<crate::ShellType>,
    backend: Option<crate::ShellType>,
    backend_url: Option<String>,
    renderer: Option<crate::ShellRenderer>,
    patterns: Option<PathBuf>,
    dev_logs: bool,
    host: crate::HostArg,
    emit_orb: Option<PathBuf>,
    source: Option<PathBuf>,
    web_client: bool,
    shell_origin: Option<String>,
    theme_sheet: orbital_core::runtime::theme::ThemeSheet,
}

/// `generate: { path, themeInputs: true }`: the themes the program at `path` paints, as `{ declared, defaults }` (the
/// definitions the program declares, in order, and the default preset it carries), which the compile boots
/// `std-theme-boot` with; nothing is generated. A data read of what the resolved program carries, no evaluation.
fn theme_inputs_path(generate: &serde_json::Value) -> Result<PathBuf, SubstrateFailure> {
    let g = Options::of("program/eval", generate)?;
    g.only("generate themeInputs", &["path", "themeInputs"])?;
    g.absolute("path", "generate themeInputs")
}

fn theme_inputs(generate: &serde_json::Value) -> Result<serde_json::Value, SubstrateFailure> {
    use orbital_core::runtime::theme::{program_theme_definitions, ThemePresets, DEFAULT_THEME_BASE};
    let op = "program/eval";
    let path = theme_inputs_path(generate)?;
    let (entry, _lazy) = super::dev::resolved_with_lazy(&path).map_err(|e| failure(format!("{op}: {e}")))?;
    let schema = entry.schema();
    let carried = schema.theme_definitions.as_deref().unwrap_or_default();
    let declared = program_theme_definitions(schema, &ThemePresets::from_definitions(carried));
    let defaults: Vec<_> = carried.iter().filter(|t| t.name == DEFAULT_THEME_BASE).collect();
    Ok(serde_json::json!({ "declared": declared, "defaults": defaults }))
}

fn generate_args(options: &serde_json::Value) -> Result<GenerateArgs, SubstrateFailure> {
    let op = "program/eval";
    Options::of(op, options)?.only("generate", &["generate"])?;
    let generate = options.get("generate").unwrap_or(&serde_json::Value::Null);
    let g = Options::of(op, generate)?;
    g.only(
        "generate",
        &[
            "path", "output", "shell", "mode", "frontend", "backend", "backendUrl", "renderer", "patterns", "devLogs", "host",
            "emitOrb", "webClient", "shellOrigin", "source", "themeSheet",
        ],
    )?;
    let web_client = g.flag("webClient")?;
    let shell_origin = g.text("shellOrigin")?;
    if shell_origin.is_some() && !web_client {
        return Err(failure(format!("{op}: `generate` takes `shellOrigin` only with `webClient`")));
    }
    let source = match g.path("source")? {
        Some(source) if !source.is_absolute() => {
            return Err(failure(format!("{op}: `generate` needs an absolute `source`, not {}", source.display())))
        }
        source => source,
    };
    Ok(GenerateArgs {
        path: g.absolute("path", "generate")?,
        output: g.absolute("output", "generate")?,
        shell: g.choice("shell")?.ok_or_else(|| failure(format!("{op}: `generate` needs the `shell` to generate for")))?,
        mode: g.choice("mode")?.unwrap_or_default(),
        frontend: g.choice("frontend")?,
        backend: g.choice("backend")?,
        backend_url: g.text("backendUrl")?,
        renderer: g.choice("renderer")?,
        patterns: g.path("patterns")?,
        dev_logs: g.flag("devLogs")?,
        host: g.choice("host")?.unwrap_or_default(),
        emit_orb: g.path("emitOrb")?,
        source,
        web_client,
        shell_origin,
        theme_sheet: theme_sheet_of(generate)?,
    })
}

fn theme_sheet_of(generate: &serde_json::Value) -> Result<orbital_core::runtime::theme::ThemeSheet, SubstrateFailure> {
    let op = "program/eval";
    let sheet = generate.get("themeSheet").ok_or_else(|| {
        failure(format!(
            "{op}: `generate` needs the program's `themeSheet` (std-theme-boot's THEME_SHEET, painted by the caller): a compile never builds its themes itself"
        ))
    })?;
    orbital_core::json_value::from_json_value(sheet).map_err(|e| failure(format!("{op}: `themeSheet` is not a theme sheet: {e}")))
}

/// What `orb compile` does and prints for `options`, in this process: `{ lines, files, warnings, nextSteps, webClient }`;
/// `webClient: true` also copies the shell's prebuilt web client into the output. The program is validated before anything
/// is generated, as the command does.
fn generate_in_process(options: &serde_json::Value) -> Result<serde_json::Value, SubstrateFailure> {
    use crate::commands::program_compile::{compile_run, CompileRequest};
    let op = "program/eval";
    let generate = options.get("generate").unwrap_or(&serde_json::Value::Null);
    if Options::of(op, generate)?.flag("themeInputs")? {
        return theme_inputs(generate);
    }
    let a = generate_args(options)?;
    let report = compile_run(CompileRequest {
        path: &a.path,
        output: &a.output,
        shell: a.shell,
        mode: a.mode,
        frontend: a.frontend,
        backend: a.backend,
        backend_url: a.backend_url.clone(),
        renderer: a.renderer,
        patterns_path: a.patterns.as_deref(),
        dev_logs: a.dev_logs,
        host: a.host,
        emit_orb: a.emit_orb.as_deref(),
        source: a.source.as_deref(),
        theme_sheet: &a.theme_sheet,
    })
    .map_err(|e| failure(format!("{op}: {e}")))?;
    let web_client = if a.web_client {
        let shell_program = crate::utils::shell_programs::locate(a.shell.program()).map_err(|e| failure(format!("{op}: {e}")))?;
        write_declared_boot_loader(&a.path, a.source.as_deref().unwrap_or(&a.path), &a.output, shell_program.description.web_client.as_deref())?;
        Some(copy_web_client(shell_program.description.web_client.as_deref(), &a.output, a.shell_origin.as_deref())?)
    } else {
        None
    };
    Ok(generate_answer(&report, web_client.as_deref()))
}

/// The bootloader's internal `__generate` entry: the `program/eval { generate }` options on stdin, `{ answer }` or `{ error }`
/// on stdout.
pub(crate) fn generate_child(options_text: &str) -> serde_json::Value {
    let answer = serde_json::from_str::<serde_json::Value>(options_text)
        .map_err(|e| failure(format!("program/eval: the generate options are not JSON: {e}")))
        .and_then(|options| generate_in_process(&options));
    match answer {
        Ok(answer) => serde_json::json!({ "answer": answer }),
        Err(e) => serde_json::json!({ "error": e.message }),
    }
}

/// `program/eval { generate }` run by a child copy of this orb: a whole program is resolved more than once and compiled,
/// and the heap that leaves behind (fragmented between the long-lived pages) ends with the child instead of staying in a
/// server for its whole life (P-049).
fn generate_in_child(options: &serde_json::Value) -> Result<serde_json::Value, String> {
    use std::io::Write;
    let exe = std::env::current_exe().map_err(|e| format!("this orb's own path: {e}"))?;
    let mut child = std::process::Command::new(exe)
        .arg("__generate")
        .env(crate::utils::bootstrap::HANDED_OFF_ENV, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .map_err(|e| format!("could not start the compile: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("the compile has no input")?
        .write_all(options.to_string().as_bytes())
        .map_err(|e| format!("could not hand the compile its request: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("the compile did not finish: {e}"))?;
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("the compile answered something that is not its report ({e}), exit {}", out.status))?;
    match (reply.get("answer"), reply.get("error").and_then(serde_json::Value::as_str)) {
        (Some(answer), _) => Ok(answer.clone()),
        (None, Some(error)) => Err(error.strip_prefix("program/eval: ").unwrap_or(error).to_string()),
        (None, None) => Err(format!("the compile answered neither a report nor an error, exit {}", out.status)),
    }
}

fn generate_answer(report: &orbital_compiler::mixed::CompileReport, web_client: Option<&Path>) -> serde_json::Value {
    serde_json::json!({
        "lines": report.lines,
        "files": report.files,
        "warnings": report.warnings,
        "nextSteps": report.next_steps,
        "webClient": web_client.map(|dir| dir.display().to_string()),
    })
}

fn resolve_parsed_with_lazy(
    schema: orbital_core::OrbitalSchema,
    path: &Path,
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<(orbital_core::OrbitalSchema, Vec<orbital_compiler::phases::lazy::ResolvedLazy>)> {
    use orbital_compiler::{phases::lazy::resolve_program_with_path, CompilerOptions};
    let mut options = CompilerOptions::from_env();
    options.inline.loader_config.reads = reads.clone();
    resolve_program_with_path(schema, &options, Some(path))
        .map(|(schema, lazy, _)| (schema, lazy))
        .map_err(|e| anyhow::anyhow!("Failed to resolve {}: {}", path.display(), e))
}

/// The program at `path` resolved with each step's `config` knob values written over its trait's defaults, as
/// [`run_cascade`] runs it.
#[cfg(test)]
fn resolve_with_step_config(path: &Path, steps: &[serde_json::Value]) -> anyhow::Result<orbital_core::OrbitalSchema> {
    resolve_with_step_config_at(path, path, steps)
}

/// [`resolve_with_step_config`] for the program text at `path`, resolved as the source at `source` (its imports and
/// its `locales/` catalogs sit beside the source, not beside a scratch copy).
fn resolve_with_step_config_at(path: &Path, source: &Path, steps: &[serde_json::Value]) -> anyhow::Result<orbital_core::OrbitalSchema> {
    let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", path.display()))?;
    let text = orbital_core::step_replay::with_step_config(&text, steps).map_err(|e| anyhow::anyhow!(e))?.unwrap_or(text);
    resolve_for_replay(parsed_text(&text, path)?, path, source)
}

/// A program handed as a copy at `path`, resolved for a replay: its imports resolve against the copy (an atom that names
/// its own behavior must not import itself), and its `locales/` catalogs come from beside `source`, its own file.
fn resolve_for_replay(program: orbital_core::OrbitalSchema, path: &Path, source: &Path) -> anyhow::Result<orbital_core::OrbitalSchema> {
    Ok(resolve_for_replay_with_lazy(program, path, source, &orbital_core::read_set::ReadRecorder::new())?.0)
}

/// [`resolve_for_replay`] with the program's `uses lazy` children, which the replay's kernel mounts on first need (EXEC-LOAD-2).
fn resolve_for_replay_with_lazy(
    program: orbital_core::OrbitalSchema,
    path: &Path,
    source: &Path,
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<(orbital_core::OrbitalSchema, Vec<orbital_compiler::phases::lazy::ResolvedLazy>)> {
    let (mut resolved, lazy) = resolve_parsed_with_lazy(program, path, reads)?;
    if source != path && resolved.locales.as_ref().is_some_and(|locales| !locales.is_empty()) {
        let catalogs = replay_catalogs(&mut resolved, path, source, reads)?;
        resolved.messages = Some(catalogs);
    }
    Ok((resolved, lazy))
}

/// The catalogs of a program handed as a copy at `path` whose own file is `source`: the program's own (`.`) from beside
/// `source`, each imported behavior's from where the copy's resolution measured it (its directory is relative to `path`).
fn replay_catalogs(
    resolved: &mut orbital_core::OrbitalSchema,
    path: &Path,
    source: &Path,
    reads: &orbital_core::read_set::ReadRecorder,
) -> anyhow::Result<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>> {
    let sources = resolved.metadata.as_mut().and_then(|m| m.message_sources.take());
    let part = |resolved: &mut orbital_core::OrbitalSchema, own: bool, at: &Path| -> anyhow::Result<_> {
        if let Some(metadata) = resolved.metadata.as_mut() {
            metadata.message_sources = sources.as_ref().map(|all| all.iter().filter(|(_, dir)| (dir.as_str() == ".") == own).map(|(n, d)| (n.clone(), d.clone())).collect());
        }
        orbital_compiler::phases::messages::merged_catalogs(resolved, at.parent().unwrap_or(Path::new(".")), reads)
            .map_err(|e| anyhow::anyhow!("the catalogs beside {}: {e}", at.display()))
    };
    let mut merged = part(resolved, false, path)?;
    for (locale, own) in part(resolved, true, source)? {
        merged.entry(locale).or_default().extend(own);
    }
    if let Some(metadata) = resolved.metadata.as_mut() {
        metadata.message_sources = sources;
    }
    Ok(merged)
}

/// A replay asked to keep rows in memory (`program/step` `store: "memory"`): every row ask goes to the replay's own
/// in-memory store, as for a program that declares no store driver, instead of into the declared `.lolo` driver.
fn without_store_drivers(schema: &mut orbital_core::OrbitalSchema) {
    use orbital_core::schema::EntityRef;
    schema.store = None;
    for orbital in &mut schema.orbitals {
        for entity in orbital.entity_refs_mut() {
            if let EntityRef::Inline(definition) = entity {
                definition.store = None;
            }
        }
    }
}

/// [`without_store_drivers`] for each lazy child, nested ones included: a lazy orbital that mounts in a memory replay reads and writes memory too.
fn lazy_without_store_drivers(lazy: &mut [orbital_compiler::phases::lazy::ResolvedLazy]) {
    for child in lazy {
        without_store_drivers(&mut child.schema);
        lazy_without_store_drivers(&mut child.lazy);
    }
}

/// How [`run_cascade`] plays its steps.
struct CascadeOptions {
    live: bool,
    cost: bool,
    keep_states: bool,
    memory_store: bool,
    entity_after: bool,
}

/// Replays `steps` on the program at `path` (`orb execute --steps`); `live` answers their os/* and http asks on the
/// native program host instead of leaving keyed ones pending (G-ORB-459).
/// `keep_states` keeps every trait's state and every executed trait's entity on each step, which only the raw report prints.
fn run_cascade(path: &Path, source: &Path, steps: &serde_json::Value, options: CascadeOptions, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<orbital_core::step_replay::StepReport> {
    let CascadeOptions { live, cost, keep_states, memory_store, entity_after } = options;
    use orbital_core::runtime::{EntitySource, InMemoryEntityCache, RuntimeKernel};
    use orbital_core::step_replay::{play_steps, replay_dispatch, trait_definitions, with_step_config, ReplayParts, StepAnswers, StepClock, StepCredentials, StepSetup};
    let steps = steps.as_array().ok_or_else(|| anyhow::anyhow!("--steps must be a JSON array"))?;
    let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", path.display()))?;
    let text = with_step_config(&text, steps).map_err(|e| anyhow::anyhow!(e))?.unwrap_or(text);
    let program = parsed_text(&text, path)?;
    let (mut resolved, mut lazy) = resolve_for_replay_with_lazy(program.clone(), path, source, reads)?;
    if memory_store {
        without_store_drivers(&mut resolved);
        lazy_without_store_drivers(&mut lazy);
    }
    let defs = trait_definitions(&resolved);
    let clock = StepClock::new();
    clock.start(steps);
    let live_host = if live {
        let files = crate::commands::dev::resolve_schema_to_temp(program, path)?;
        let config = orbital_shell_rust::host::HostConfig {
            substrate: Some(orbital_shell_rust::host::SubstratePort(std::sync::Arc::new(ProgramHost))),
            clock: Some(clock.dispatch_clock()),
            halves: orbital_core::runtime::config::ProgramHalves::Whole,
            ..orbital_shell_rust::host::HostConfig::default()
        };
        let host = orbital_shell_rust::host::boot::boot_file_with(&files.path(), &std::env::vars().collect(), false, config)?;
        Some((host, files))
    } else {
        None
    };
    let replay_kernel;
    let lazy_dir;
    let kernel: &RuntimeKernel = match &live_host {
        Some((host, _files)) => host.kernel(),
        None => {
            replay_kernel = RuntimeKernel::new(
                orbital_core::RuntimeEnvironment::Server,
                std::sync::Arc::new(InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
                { let mut c = orbital_core::KernelConfig::new(orbital_core::runtime::config::HostScheduler::CallingThread); c.clock = Some(clock.dispatch_clock()); c.test_hosts = true; c.halves = orbital_core::runtime::config::ProgramHalves::Whole; c },
            );
            replay_kernel.set_os_anchors(orbital_core::runtime::os_host::OsAnchors::of_process());
            if !lazy.is_empty() {
                lazy_dir = crate::commands::dev::scratch_dir("orbital-replay-lazy-")?;
                orbital_compiler::phases::lazy::write_resolved_lazy(lazy_dir.path(), &lazy)?;
                replay_kernel.set_lazy_source(std::sync::Arc::new(orbital_core::runtime::FileLazySource::beside(&lazy_dir.path().join("program.orb"))));
            }
            replay_kernel.register_schema(resolved).map_err(|e| anyhow::anyhow!("Failed to register {}: {e}", path.display()))?;
            replay_kernel.set_runs_client_traits(true);
            &replay_kernel
        }
    };
    let credentials = StepCredentials::new();
    let answers = StepAnswers::new();
    if cost && live_host.is_none() {
        orbital_core::alloc_meter::set_metering(true);
        kernel.set_cost_meter(orbital_core::alloc_meter::native_meter());
    }
    if cost && kernel.cost_meter().is_none() {
        tracing::warn!(target: orbital_core::logging::ns::CLI, "program/step: cost was asked but this orb counts no allocations (no counting allocator), so no step carries a cost");
    }
    let setup = StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live, keep_states, record_entity_after: entity_after };
    play_steps(kernel, &setup, steps, &mut |trait_name, fire, payload, settle_ms, session| match &live_host {
        Some((host, _files)) => {
            let orbital_core::step_replay::StepFire::Event(event) = fire else {
                return Err("a tick step applies to a replay with no live host only".to_string());
            };
            host.tap_completions();
            let played = host.dispatch(session, trait_name, orbital_core::RUNTIME_SINGLETON, event, payload).map_err(|e| e.to_string());
            settle_open_calls(host, settle_ms);
            let completions = host.take_completions();
            played.and_then(|dispatched| orbital_core::step_replay::with_completions(dispatched, completions))
        }
        None => replay_dispatch(&ReplayParts { kernel, credentials: &credentials, answers: &answers }, trait_name, fire, payload, session, cost),
    })
    .map_err(|refusal| anyhow::anyhow!(refusal.error))
}

/// A live step waits for its open keyed calls to end; with `settleMs`, one still open after it is cancelled.
fn settle_open_calls(host: &orbital_shell_rust::host::Host, settle_ms: Option<f64>) {
    let stop = match settle_ms {
        Some(ms) => orbital_shell_rust::host::run::Stop::after(std::time::Duration::from_millis(ms.max(0.0) as u64)),
        None => orbital_shell_rust::host::run::Stop::default(),
    };
    orbital_shell_rust::host::run::hold(host, &stop);
}

fn issues(report: &serde_json::Value, key: &str) -> Vec<serde_json::Value> {
    report
        .get(key)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

impl ProgramHost {
    /// `program/prove program { path? }`: every spec proposition (`@invariant`, `@holds`, `@ensures`) the program cannot be
    /// proved to keep, as `{ findings: [{ verdict, reason, counterexample?, site, proposition }] }`. `verdict` is
    /// `violated` (a counterexample the evaluator confirmed) or `unproved` (the prover could not decide, `reason` says why
    /// and `counterexample` is the possible one when it found one); a proved proposition is no finding. With `path` (absolute)
    /// the file is resolved first and the program argument is not read; otherwise the program argument is proved as given.
    fn prove(args: &[Value]) -> Result<Value, SubstrateFailure> {
        let op = "program/prove";
        let options = to_json(args.get(1).unwrap_or(&Value::Null));
        let given: orbital_core::OrbitalSchema;
        let entry;
        let schema: &orbital_core::OrbitalSchema = if options.is_null() || options.as_object().is_some_and(|o| !o.contains_key("path")) {
            let program = program_arg(op, args.first())?;
            if let Some(o) = options.as_object() {
                Options { op, map: o }.only("program", &[])?;
            }
            given = orbital_core::json_value::from_json_value(&program).map_err(|e| failure(format!("{op}: not a program: {e}")))?;
            &given
        } else {
            let options = Options::of(op, &options)?;
            options.only("path", &["path"])?;
            let path = options.absolute("path", "path")?;
            entry = super::dev::resolved_file_for_prover(&path).map_err(|e| failure(format!("{op}: {e}")))?;
            entry.schema()
        };
        serialized(&orbital_core::proof::prove_report(schema))
    }

    /// `program/os-grants program { path?, final? }`: the static `os/` grant check of the lowered program as typed findings
    /// `{ findings: [{ code, orbital?, call?, entry?, site, grant?, app?, argument?, via? }] }` (`code` is `missing`, `unused`,
    /// `entry-invalid` or `target-not-static`). With `final` the finished program is checked, where a config-fed target is
    /// a literal; otherwise the program as written. With `path` (absolute) the file is resolved first.
    fn os_grants(args: &[Value]) -> Result<Value, SubstrateFailure> {
        let op = "program/os-grants";
        let options = to_json(args.get(1).unwrap_or(&Value::Null));
        let given: orbital_core::OrbitalSchema;
        let (schema, pass): (&orbital_core::OrbitalSchema, _) = if options.is_null() {
            let program = program_arg(op, args.first())?;
            given = orbital_core::json_value::from_json_value(&program).map_err(|e| failure(format!("{op}: not a program: {e}")))?;
            (&given, orbital_core::runtime::os_grants::OsGrantPass::Written)
        } else {
            let options = Options::of(op, &options)?;
            options.only("path", &["path", "final"])?;
            let pass = if options.flag("final")? { orbital_core::runtime::os_grants::OsGrantPass::Final } else { orbital_core::runtime::os_grants::OsGrantPass::Written };
            if options.map.contains_key("path") {
                let path = options.absolute("path", "path")?;
                given = resolved_whole(&path).map_err(|e| failure(format!("{op}: {e}")))?;
                (&given, pass)
            } else {
                let program = program_arg(op, args.first())?;
                given = orbital_core::json_value::from_json_value(&program).map_err(|e| failure(format!("{op}: not a program: {e}")))?;
                (&given, pass)
            }
        };
        let findings = orbital_core_eval::os_grants::os_grant_findings(schema, pass).map_err(|e| failure(format!("{op}: {}: {e}", e.code())))?;
        serialized(&orbital_core::runtime::os_grants::OsGrantsReport { findings })
    }

    /// `program/validate { report: true, path, denyWarnings?, findings? }`: the report `orb validate --json` prints
    /// for the file at the absolute `path` (lowering, types, every validator finding with its source position); each of
    /// `findings` (a std lint's) joins the errors or warnings by its severity, positioned the same way.
    /// With `catalogs: true` (and no `patterns`, `services` or `findings`) the report holds the program's
    /// `ORB_I18N_*` catalog findings alone, as the full report carries them: the check for a change to catalogs only.
    /// With `prepare: true` (and no `findings`) it answers the report without lint findings and holds the work up to
    /// them for the program's next report, which places the lint's `findings` in it: run beside the lint.
    fn validation_report(options: &serde_json::Value, reads: &orbital_core::read_set::ReadRecorder) -> Result<Value, SubstrateFailure> {
        let op = "program/validate";
        let path = options
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(std::path::Path::new)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| failure(format!("{op}: `report` needs the program's absolute `path`")))?;
        let flag = |key: &str| match options.get(key) {
            None | Some(serde_json::Value::Null) => Ok(false),
            Some(serde_json::Value::Bool(b)) => Ok(*b),
            Some(_) => Err(failure(format!("{op}: `{key}` must be a boolean"))),
        };
        for key in options.as_object().into_iter().flat_map(|o| o.keys()) {
            if !["report", "path", "denyWarnings", "patterns", "services", "findings", "catalogs", "prepare"].contains(&key.as_str()) {
                return Err(failure(format!("{op}: unsupported option \"{key}\" with `report`")));
            }
        }
        if flag("catalogs")? {
            reads.note_unrepeatable(op);
        }
        if flag("catalogs")? {
            if let Some(other) = ["patterns", "services", "findings"].into_iter().find(|key| !matches!(options.get(*key), None | Some(serde_json::Value::Null))) {
                return Err(failure(format!("{op}: `catalogs` answers the catalog findings alone and takes no `{other}`")));
            }
            let report = crate::utils::validation::catalog_validation_report(path, flag("denyWarnings")?).map_err(|e| failure(format!("{op}: {e}")))?;
            return serialized(&report);
        }
        let file = |key: &str| match options.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(p)) => Ok(Some(std::path::PathBuf::from(p))),
            Some(_) => Err(failure(format!("{op}: `{key}` must be a path"))),
        };
        let (patterns, services) = (file("patterns")?, file("services")?);
        let findings: Vec<orbital_compiler::phases::validation::report::ProgramFinding> = match options.get("findings") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(list) => orbital_core::json_value::from_json_value(list)
                .map_err(|e| failure(format!("{op}: `findings` must be a list of {{ code, path, message, suggestion, severity: \"error\" | \"warning\" }}: {e}")))?,
        };
        if flag("prepare")? {
            if flag("catalogs")? || !findings.is_empty() {
                return Err(failure(format!("{op}: `prepare` holds the report the lint's `findings` complete and takes neither them nor `catalogs`")));
            }
            let report = crate::utils::validation::prepared_validation_report(path, patterns.as_deref(), services.as_deref(), flag("denyWarnings")?, reads)
                .map_err(|e| failure(format!("{op}: {e}")))?;
            return serialized(&report);
        }
        let report = crate::utils::validation::validation_report_reading(
            path,
            patterns.as_deref(),
            services.as_deref(),
            flag("denyWarnings")?,
            &findings,
            reads,
        )
            .map_err(|e| failure(format!("{op}: {e}")))?;
        serialized(&report)
    }

    /// `program/read { resolve: true, path, output? }`: what `orb resolve <path> [--output]` prints
    /// and writes, as `{ program, text, loadedResolved, programPath?, catalogs? }` (`loadedResolved`: the source carried the `resolved` stamp, EXEC-LOAD-1, and is answered as it was read, `output` unwritten; `programPath`: the source when it was resolved, `output` when written, absent in memory); the file at the absolute `path` is read, not `text`. A program that declares locales and has no `output` answers each locale's merged catalog in `catalogs` (locale to qualified key to message) and writes nothing.
    /// `text: false` without `output` answers `{ program, lazy: [{ orbital, program }] }` and writes nothing, so a program with lazy
    /// behaviors or locales is not refused (the lint input reads programs this way); with `output` it is the same read without `text` in the answer.
    /// `owners: true` (with `text: false`, no `output`) adds `owners`, the root program's owners fact in `program/inputs { owners: true }`'s shape,
    /// from a kernel the program is only registered in: nothing of it runs.
    fn read_resolved(inspection: &ProgramReadInspection) -> Result<Value, SubstrateFailure> {
        let path = absolute_path("program/read", inspection.path.as_deref(), "resolve")?;
        let path = path.as_path();
        let output = inspection.output.as_deref().map(PathBuf::from);
        let text_off = output.is_none() && inspection.text == Some(false);
        let answered = |asked: Option<bool>, field: &str| match asked {
            None | Some(false) => Ok(false),
            Some(true) if text_off => Ok(true),
            Some(true) => Err(failure(format!("program/read: `{field}` answers with `text: false` and no `output`"))),
        };
        let placements = answered(inspection.placements, "placements")?;
        let owners = answered(inspection.owners, "owners")?;
        let origin = answered(inspection.origin, "origin")?;
        let load_check = answered(inspection.load_check, "loadCheck")?;
        let hosts = answered(inspection.hosts, "hosts")?;
        let guests = answered(inspection.guests, "guests")?;
        let client_dropped = answered(inspection.client_dropped, "clientDropped")?;
        let guest_paths: Vec<GuestPath> = match &inspection.guest_paths {
            Some(items) => orbital_core::value_deserialize::from_value(items)
                .map_err(|e| failure(format!("program/read: `guestPaths` is a list of {{ path, env }}: {e}")))?,
            None => Vec::new(),
        };
        if !guest_paths.is_empty() && !text_off {
            return Err(failure("program/read: `guestPaths` answers with `text: false` and no `output`".to_string()));
        }
        if text_off {
            let facts = ReadFacts { placements, owners, origin, load_check, hosts, guests, client_dropped, guest_paths: &guest_paths };
            return resolved_value_with(path, facts).map_err(|e| failure(format!("program/read: {e}")));
        }
        let with_text = inspection.text != Some(false);
        let read = resolved_read(path, output.as_deref())
            .map_err(|e| failure(format!("program/read: {e}")))?;
        let program: Value = orbital_core::json_value::program_from_json(read.text.as_bytes()).map_err(|e| failure(e.to_string()))?;
        let mut fields = orbital_core::ValueMap::default();
        fields.insert("program".into(), program);
        fields.insert("loadedResolved".into(), Value::Bool(read.loaded_resolved));
        if let Some(program_path) = &read.program_path {
            fields.insert("programPath".into(), Value::String(program_path.display().to_string().into()));
        }
        if with_text {
            fields.insert("text".into(), Value::String(read.text.into()));
        }
        let answer = Value::object(fields);
        release_transients();
        Ok(answer)
    }

    /// `program/read { stamp: true, path, prior?, imports?, output? }`: what `orb stamp` prints, as `{ program, text }`;
    /// with `output` the stamped text is written to that file (as `--output`) and printed by nobody.
    fn read_stamped(options: &serde_json::Value, inspection: &ProgramReadInspection) -> Result<Value, SubstrateFailure> {
        Options::of("program/read", options)?.only("stamp", &["stamp", "path", "prior", "imports", "output"])?;
        let path = absolute_path("program/read", inspection.path.as_deref(), "stamp")?;
        let prior = inspection.prior.as_deref().map(PathBuf::from);
        let imports = inspection.imports.as_deref().map(PathBuf::from);
        let output = inspection.output.as_deref().map(PathBuf::from);
        let schema = stamped_schema(&path, prior.as_deref(), imports.as_deref()).map_err(|e| failure(format!("program/read: {e}")))?;
        let text = stamped_text(&schema).map_err(|e| failure(format!("program/read: {e}")))?;
        if let Some(out) = &output {
            std::fs::write(out, &text)
                .map_err(|e| failure(format!("program/read: Failed to write {}: {e}", out.display())))?;
        }
        let program = orbital_core::value_serialize::to_canonical_value(&schema).map_err(|e| failure(format!("program/read: {e}")))?;
        let mut answer = orbital_core::ValueMap::default();
        answer.insert("program".into(), program);
        answer.insert("text".into(), Value::string(text));
        Ok(Value::object(answer))
    }

    /// `program/read { references: true, path }`: `{ program, files, references }`, the program at the absolute `path` as
    /// it reads before resolution, each imported file's orbitals once under its key (the file's path relative to the
    /// program's directory, `#2`, `#3`, ... for a file imported again under differing `config`), and each reference as
    /// `{ kind, alias, name, path, callSite, declaration }`: the reference as written, and its declaration addressed as
    /// `{ file, index }` (an orbital), `{ file, orbital, trait }` (a trait of that file's orbital) or, for a `uses`, the
    /// import's app-level config.
    fn read_references(options: &serde_json::Value, inspection: &ProgramReadInspection) -> Result<Value, SubstrateFailure> {
        Options::of("program/read", options)?.only("references", &["references", "path"])?;
        let path = absolute_path("program/read", inspection.path.as_deref(), "references")?;
        let (program, answer) = referenced_program(&path)
            .map_err(|e| failure(format!("program/read: {e}")))?;
        let (files, references) = match answer {
            Some(answer) => (answer.files, answer.references),
            None => (Value::object(orbital_core::ValueMap::default()), Value::array(Vec::new())),
        };
        Ok(Value::object(orbital_core::ValueMap::from_iter([
            ("program".into(), program),
            ("files".into(), files),
            ("references".into(), references),
        ])))
    }

    /// `program/print { target, path, section?, format?, only?, map?, output?, inspectSource?, documentVersion?, unit?,
    /// out?, signKey?, keyId? }`: what `orb emit <target> <path>` prints, as `{ text, stderr }`; the files `orb emit`
    /// writes (`output`, the source map, `out`) are written.
    fn print_target(options: &serde_json::Value) -> Result<Value, SubstrateFailure> {
        let options = Options::of("program/print", options)?;
        options.only(
            "target",
            &[
                "target", "path", "section", "format", "only", "map", "output", "inspectSource", "documentVersion",
                "unit", "out", "signKey", "keyId", "themeSheet",
            ],
        )?;
        let target: PrintTarget = options
            .choice("target")?
            .ok_or_else(|| failure("program/print: `target` must be orb, lolo, ts or manifest"))?;
        let path = options.absolute("path", "target")?;
        let (sign_key, key_id) = (options.path("signKey")?, options.text("keyId")?);
        if sign_key.is_some() != key_id.is_some() {
            return Err(failure("program/print: `signKey` and `keyId` go together"));
        }
        let inspect_source = options.path("inspectSource")?;
        let document_version = options.number("documentVersion")?;
        if document_version.is_some() && inspect_source.is_none() {
            return Err(failure("program/print: `documentVersion` needs `inspectSource`"));
        }
        let request = PrintRequest {
            target,
            path,
            section: options.text("section")?,
            output: options.path("output")?,
            format: options.choice::<PrintFormat>("format")?,
            only: options.text("only")?,
            map: options.flag("map")?,
            unit: options.text("unit")?,
            out: options.path("out")?,
            signer: sign_key.zip(key_id),
            theme_sheet: match options.map.get("themeSheet") {
                None | Some(serde_json::Value::Null) => None,
                Some(sheet) => {
                    orbital_core::json_value::from_json_value::<orbital_core::runtime::theme::ThemeSheet>(sheet)
                        .map_err(|e| failure(format!("program/print: `themeSheet` is not a theme sheet: {e}")))?;
                    Some(sheet.clone())
                }
            },
        };
        let mut printed = Printed::default();
        match inspect_source {
            Some(original) => {
                if target != PrintTarget::Orb {
                    return Err(failure("program/print: --inspect-source requires the orb target"));
                }
                let source = std::fs::read_to_string(&request.path).map_err(|e| failure(format!("program/print: Failed to read {}: {e}", request.path.display())))?;
                let envelope = super::program_inspect::inspect(&source, &serde_json::json!({ "path": original, "version": document_version }))?;
                printed.write(&envelope.to_string(), request.output.as_deref()).map_err(|e| failure(format!("program/print: {e}")))?;
            }
            None => request.print(&mut printed).map_err(|e| failure(format!("program/print: {e}")))?,
        }
        from_json(serde_json::json!({ "text": printed.stdout, "stderr": printed.stderr }))
    }

    /// `program/eval { generate: { path, output, shell, mode?, frontend?, backend?, backendUrl?, renderer?, patterns?, devLogs?,
    /// host?, listenHost?, port?, emitOrb?, webClient?, source? } }`: what `orb compile` does and prints, as `{ lines, files,
    /// warnings, nextSteps, webClient }`; `webClient: true` also copies the shell's prebuilt web client into the output. The program is validated before anything is generated, as the command does.
    fn eval_generate(options: &serde_json::Value) -> Result<Value, SubstrateFailure> {
        let generate = options.get("generate").unwrap_or(&serde_json::Value::Null);
        if Options::of("program/eval", generate)?.flag("themeInputs")? {
            theme_inputs_path(generate)?;
        } else {
            generate_args(options)?;
        }
        from_json(generate_in_child(options).map_err(|e| failure(format!("program/eval: {e}")))?)
    }

    fn read(&self, text: &str, reads: &orbital_core::read_set::ReadRecorder) -> Result<Value, SubstrateFailure> {
        let scratch = Scratch::new("almadar-program")?;
        let path = scratch.write("program.lolo", text)?;
        match orb_value(text, &path.display().to_string(), reads) {
            Ok(json) => from_json(json),
            Err(lowering) => {
                reads.note_unrepeatable("program/read: a text that does not lower");
                let report =
                    crate::utils::validation::validation_report(&path, None, None, true, &[])
                        .map_err(|e| failure(format!("program/read: {e}")))?;
                let report = serde_json::to_value(&report).map_err(|e| failure(e.to_string()))?;
                let found: Vec<serde_json::Value> = issues(&report, "errors")
                    .into_iter()
                    .chain(issues(&report, "warnings"))
                    .collect();
                if found.is_empty() {
                    return Err(failure(format!("program/read: {lowering}")));
                }
                let messages: Vec<&str> = found
                    .iter()
                    .filter_map(|i| i.get("message").and_then(serde_json::Value::as_str))
                    .collect();
                Err(SubstrateFailure {
                    message: format!(
                        "program/read: {} validation issue(s): {}",
                        found.len(),
                        messages.join("; ")
                    ),
                    errors: found.into_iter().map(from_json).collect::<Result<_, _>>()?,
                })
            }
        }
    }

    fn print(&self, program: serde_json::Value) -> Result<Value, SubstrateFailure> {
        let scratch = Scratch::new("almadar-program")?;
        let text = program.to_string();
        let path = scratch.write("program.orb", &text)?;
        lolo_text(&text, &path.display().to_string())
            .map(Value::string)
            .map_err(|e| failure(format!("program/print: {e}")))
    }

    fn validate(
        &self,
        program: serde_json::Value,
        options: Option<&Value>,
    ) -> Result<Value, SubstrateFailure> {
        let mut prior: Option<serde_json::Value> = None;
        match options.map(to_json) {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(map)) => {
                for (key, value) in map {
                    match (key.as_str(), value) {
                        ("prior", p) => {
                            prior = Some(program_arg(
                                "program/validate prior",
                                from_json(p).ok().as_ref(),
                            )?)
                        }
                        (other, _) => {
                            return Err(failure(format!(
                                "program/validate: unsupported option \"{other}\""
                            )))
                        }
                    }
                }
            }
            Some(_) => return Err(failure("program/validate: options must be an object")),
        }
        let checked = stamp_and_validate("program/validate", &program, prior.as_ref())?;
        from_json(
            serde_json::json!({ "valid": checked.valid, "errors": checked.errors, "warnings": checked.warnings }),
        )
    }

    fn describe_target(
        op: &str,
        value: Option<&Value>,
    ) -> Result<DescribeTarget, SubstrateFailure> {
        use DescribeTarget;
        let json = value.map(to_json).unwrap_or(serde_json::Value::Null);
        let behavior = json
            .get("behavior")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        match (
            behavior,
            json.get("trait"),
            json.get("orbital").and_then(serde_json::Value::as_str),
        ) {
            (Some(_), Some(_), _) => Ok(DescribeTarget::Value(json)),
            (Some(behavior), None, Some(orbital)) => Ok(DescribeTarget::Spec(format!(
                "{behavior}.orbitals.{orbital}"
            ))),
            (Some(behavior), None, None) => Ok(DescribeTarget::Spec(behavior)),
            (None, _, _) => Err(failure(format!(
                "{op}: expected {{ behavior }}, an orbital value or a trait value"
            ))),
        }
    }

    fn behavior_of(op: &str, value: Option<&Value>) -> Result<String, SubstrateFailure> {
        value
            .map(to_json)
            .and_then(|v| {
                v.get("behavior")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .ok_or_else(|| failure(format!("{op}: expected a value naming its behavior")))
    }

    /// `behavior/catalog`: the listing as rows, each with no vectors (`vectors: {}`, `model: ""`): the shipped vectors and the
    /// topics view are std's (`std-orb-behaviors`, `std-orb-vectors`). `texts: true` adds the facts the
    /// embedding texts read: `name`, `rank` and `textOrder` (the package's first-mention place and the row's path order), `defaultEntityName`, `connectableEvents` and the raw `capabilitiesText`.
    fn catalog(scope: Option<&Value>, options: Option<&Value>) -> Result<Value, SubstrateFailure> {
        let scope = BehaviorCatalogScope::read(scope).map_err(refused)?;
        let options = BehaviorCatalogOptions::read(options).map_err(refused)?;
        let paths = scope.paths;
        let exposure = scope.exposure.unwrap_or_default();
        let with_traits = options.traits != Some(false);
        let with_texts = options.texts == Some(true);
        let started = std::time::Instant::now();
        // A plain listing needs only path and header facts; traits and the embedding texts need the lowered program.
        let depth = if with_traits || with_texts { reflect::RowDepth::Program } else { reflect::RowDepth::Header };
        let rows = reflect::catalog_rows(&paths, &exposure, depth, &mut |prefix, name, error| {
            tracing::warn!(target: orbital_core::logging::ns::CLI, "skipped {prefix}/{name}: {error}");
        })
        .map_err(|e| failure(format!("behavior/catalog: {e}")))?;
        let entries: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|r| {
                let key = format!("{}/{}", r.prefix, r.row.name);
                let mut entry = serde_json::json!({
                    "behavior": key,
                    "package": r.package,
                    "topic": r.row.topic,
                    "level": r.row.level,
                    "description": r.row.description,
                    "capabilities": r.row.capabilities.as_deref().into_iter().flat_map(|s| s.split(',')).map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>(),
                    "importPath": orbital_lolo::registry::import_path(&r.prefix, &r.row.name),
                    "value": { "behavior": key },
                    "vectors": {},
                    "model": "",
                });
                if let Some(e) = r.row.exposure {
                    entry["exposure"] = e.into();
                }
                if let Some(p) = r.row.pattern {
                    entry["pattern"] = p.into();
                }
                if with_traits {
                    entry["traits"] = r.row.traits.iter().map(|t| serde_json::json!({ "behavior": key, "trait": t })).collect();
                }
                if with_texts {
                    entry["name"] = r.row.name.into();
                    entry["rank"] = r.rank.into();
                    entry["textOrder"] = (r.rank * 1_000_000 + r.order).into();
                    entry["defaultEntityName"] = r.row.default_entity_name.into();
                    entry["connectableEvents"] = r.row.connectable_events.into();
                    if let Some(c) = r.row.capabilities {
                        entry["capabilitiesText"] = c.into();
                    }
                }
                entry
            })
            .collect();
        tracing::debug!(target: orbital_core::logging::ns::CLI, total_ms = started.elapsed().as_millis() as u64, "behavior/catalog answered");
        from_json(serde_json::Value::Array(entries))
    }

    /// `behavior/describe`: a description without vectors; the knob vectors and the forwarded controls are std's to attach.
    fn describe(op: &str, value: Option<&Value>, options: Option<&Value>) -> Result<Value, SubstrateFailure> {
        let detail = options.map(to_json).and_then(|o| o.get("detail").and_then(serde_json::Value::as_str).map(str::to_string));
        let described = match (detail.as_deref(), Self::describe_target(op, value)?) {
            (Some("summary"), DescribeTarget::Spec(spec)) => reflect::describe_summary(&spec),
            (Some("summary"), DescribeTarget::Value(_)) => Err(anyhow::anyhow!("a summary describes {{ behavior }} or an orbital, not a trait value")),
            (Some(other), _) => Err(anyhow::anyhow!("`detail` is \"summary\" or left out, not \"{other}\"")),
            (None, target) => reflect::describe(target, None),
        }
        .map_err(|e| failure(format!("{op}: {e}")))?;
        from_json(described)
    }

    /// `behavior/packages`: each installed behavior package's `{ root, prefix, vectors, vectorsRel, vectorsIn }`,
    /// `vectors` being the `orb.vectors` snapshot the lock resolves (the cached sidecar when locked), `null` when none
    /// is declared. `vectorsIn` is a fixed anchor a program spells as a literal and `vectorsRel` the snapshot relative
    /// to it: `"node-modules"` (`<cwd>/node_modules`, rel starting at the package name), `"sidecars"` (the default
    /// `~/.almadar/sidecars`, rel the cached name) or `"outside"` (anything else, rel `null`).
    fn packages() -> Result<Value, SubstrateFailure> {
        let cwd = std::env::current_dir().map_err(|e| failure(e.to_string()))?;
        let packages = discover_packages(&cwd)
            .map_err(|e| failure(format!("behavior/packages: {e}")))?;
        let mut out = Vec::new();
        for pkg in &packages {
            let vectors = resolve_vectors(
                pkg,
                &UreqFetcher,
            )
            .map_err(|e| failure(format!("behavior/packages: {e}")))?;
            let place = vectors.as_deref().map(|path| vectors_place(path, &cwd, &orbital_core::behavior_packages::sidecar_cache_dir()));
            out.push(serde_json::json!({
                "root": pkg.root.to_string_lossy(),
                "prefix": pkg.prefix,
                "vectors": vectors.as_ref().map(|v| v.to_string_lossy().into_owned()),
                "vectorsRel": place.as_ref().and_then(|p| p.rel.clone()),
                "vectorsIn": place.as_ref().map(|p| p.kind),
            }));
        }
        from_json(serde_json::Value::Array(out))
    }

    /// `behavior/source`: the behavior as a program; with `options.file: true`, its source file as `{ path, source }`
    /// (the file text), what `orb mcp`'s `read_behavior` answers.
    fn source(
        op: &str,
        value: Option<&Value>,
        options: Option<&Value>,
    ) -> Result<Value, SubstrateFailure> {
        let behavior = Self::behavior_of(op, value)?;
        if option_flag(options, "file") == Some(true) {
            let path = reflect::behavior_source_path(&behavior)
                .map_err(|e| failure(format!("{op}: {e}")))?;
            let source = std::fs::read_to_string(&path)
                .map_err(|e| failure(format!("{op}: {}: {e}", path.display())))?;
            return from_json(serde_json::json!({ "path": path, "source": source }));
        }
        let source = reflect::source(&behavior)
            .map_err(|e| failure(format!("{op}: {e}")))?;
        from_json(source)
    }

    fn resolve_behavior(&self, behavior: &str, split_pages: bool) -> Result<Value, SubstrateFailure> {
        let path = reflect::behavior_source_path(behavior)
            .map_err(|e| failure(format!("behavior/resolve: {e}")))?;
        resolved_behavior_program(&path, behavior, split_pages).map_err(|e| failure(format!("behavior/resolve: {e}")))
    }

    /// `behavior/resolve <behavior> { lazy: <file> }`: one `uses lazy` program of the behavior, resolved, by the file its
    /// lazy page names; a file the behavior has no lazy page for is refused `not-found`.
    fn resolve_lazy_behavior(&self, behavior: &str, file: &str, split_pages: bool) -> Result<Value, SubstrateFailure> {
        let path = reflect::behavior_source_path(behavior)
            .map_err(|e| failure(format!("behavior/resolve: {e}")))?;
        match resolved_lazy_program(&path, file, split_pages) {
            Ok(program) => Ok(program),
            Err(LazyRead::NotFound(message)) => Err(orbital_core::runtime::agent_ports::guest_failure(
                orbital_core::runtime::os::OsErrorKind::NotFound,
                format!("behavior/resolve: {message}"),
            )),
            Err(LazyRead::Failed(e)) => Err(failure(format!("behavior/resolve: {e}"))),
        }
    }
}

/// The resolved program at `path` as `behavior/resolve` answers it: client metadata, and, when it `uses lazy`, the
/// `lazySource` its lazy programs are read from one file at a time (`behavior/resolve { lazy }`, `program/open`).
fn resolved_behavior_program(path: &Path, behavior: &str, split_pages: bool) -> anyhow::Result<Value> {
    let entry = crate::commands::dev::resolved_file_split(path, split_pages)?;
    let mut program = entry.answered(|schema| {
        let mut linked = schema.clone();
        orbital_core_eval::link::link(&mut linked).map_err(|e| anyhow::anyhow!("behavior/resolve: {e}"))?;
        let mut program = orbital_core::value_serialize::to_value(&linked)?;
        with_client_metadata(&mut program)?;
        Ok(program)
    })?;
    if let (false, Some(fields)) = (!entry.has_lazy(), program.as_object_mut()) {
        let mut source = orbital_core::ValueMap::from_iter([("behavior".into(), Value::String(behavior.into()))]);
        if split_pages {
            source.insert("splitPages".into(), Value::Bool(true));
        }
        fields.insert("lazySource".into(), Value::object(source));
    }
    Ok(program)
}

/// Why one lazy program could not be read.
#[derive(Debug)]
enum LazyRead {
    NotFound(String),
    Failed(anyhow::Error),
}

impl std::fmt::Display for LazyRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LazyRead::NotFound(message) => f.write_str(message),
            LazyRead::Failed(e) => write!(f, "{e}"),
        }
    }
}

/// The `uses lazy` program of the resolved program at `path` whose file is `file`, as the kernel names a nested child
/// (its path joined to its importer's folder), read from the lazy cache one page at a time.
fn resolved_lazy_program(path: &Path, file: &str, split_pages: bool) -> Result<Value, LazyRead> {
    let mut program = crate::commands::dev::resolved_lazy_page(path, file, split_pages)
        .map_err(LazyRead::Failed)?
        .ok_or_else(|| LazyRead::NotFound(format!("{} has no lazy page whose file is `{file}`", path.display())))?;
    orbital_core_eval::link::link(&mut program).map_err(|e| LazyRead::Failed(anyhow::anyhow!("behavior/resolve: {e}")))?;
    orbital_core_eval::link::normalize_fn_shapes(&mut program);
    orbital_core::value_serialize::to_value(&program).map_err(|e| LazyRead::Failed(anyhow::anyhow!(e.to_string())))
}

/// A resolved program is mounted by a browser kernel, which has no installed core: it carries the client metadata
/// (`orbital_core::effects::runs_on::client_program_metadata`) beside whatever `_metadata` it already has.
fn with_client_metadata(program: &mut Value) -> serde_json::Result<()> {
    let metadata = orbital_core::effects::runs_on::client_program_metadata(program.get("orbitals").unwrap_or(&Value::Null))?;
    let Some(root) = program.as_object_mut() else {
        return Ok(());
    };
    let slot = root.entry("_metadata".into()).or_insert_with(|| Value::object(orbital_core::ValueMap::default()));
    if let Some(existing) = slot.as_object_mut() {
        existing.extend(metadata);
    }
    Ok(())
}

/// `importsOf`: each `uses` of the program's orbitals as `(behavior, specifier)`, once per behavior, the behavior
/// being the specifier's trailing name (the loader's rule).
fn imported_behaviors(program: &serde_json::Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for orbital in program
        .get("orbitals")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        for u in orbital
            .get("uses")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(from) = u.get("from").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let behavior = from.rsplit('/').next().unwrap_or(from).to_string();
            if !out.iter().any(|(b, _)| *b == behavior) {
                out.push((behavior, from.to_string()));
            }
        }
    }
    out
}

fn behavior_names(imports: &[(String, String)]) -> Vec<String> {
    imports.iter().map(|(b, _)| b.clone()).collect()
}

impl ProgramHost {
    /// `behavior/dependencies`: each orbital's direct imports, then every behavior they reach, once, with its layer
    /// (`primitive` for a UI pattern factory, else its package's tier) and its own imports. Each import is resolved
    /// by the loader the program's `uses` go through, so only the behaviors reached are read.
    fn dependencies(&self, program: serde_json::Value) -> Result<Value, SubstrateFailure> {
        let op = "behavior/dependencies";
        let cwd = std::env::current_dir().map_err(|e| failure(e.to_string()))?;
        let packages = discover_packages(&cwd)
            .map_err(|e| failure(format!("{op}: {e}")))?;
        let mut loader = orbital_compiler::loader::ExternalOrbitalLoader::new(
            orbital_compiler::loader::LoaderConfig {
                base_path: cwd,
                packages: packages.clone(),
                ..Default::default()
            },
        );
        let mut orbitals = serde_json::Map::new();
        let mut queue: std::collections::VecDeque<(String, String, Option<PathBuf>)> =
            std::collections::VecDeque::new();
        for orbital in program
            .get("orbitals")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = orbital
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let own = imported_behaviors(&serde_json::json!({ "orbitals": [orbital] }));
            queue.extend(own.iter().map(|(b, spec)| (b.clone(), spec.clone(), None)));
            orbitals.insert(name, serde_json::json!(behavior_names(&own)));
        }
        let mut behaviors = serde_json::Map::new();
        while let Some((name, spec, from)) = queue.pop_front() {
            if behaviors.contains_key(&name) {
                continue;
            }
            let imported = reflect::resolve_import(
                &mut loader,
                &packages,
                &spec,
                from.as_deref(),
            )
            .map_err(|e| failure(format!("{op}: {e}")))?;
            let (layer, imports) = match imported {
                Some(b) => {
                    let layer = match (&b.pattern, b.package.as_ref().map(|p| p.name.as_str())) {
                        (Some(_), _) => "primitive",
                        (None, Some("@almadar/std")) => "std",
                        (None, Some("@almadar-io/behaviors")) => "io",
                        (None, _) => "unknown",
                    };
                    let imports = imported_behaviors(&b.program);
                    queue.extend(imports.iter().map(|(n, s)| (n.clone(), s.clone(), Some(b.path.clone()))));
                    (layer, behavior_names(&imports))
                }
                None => ("unknown", Vec::new()),
            };
            behaviors.insert(
                name,
                serde_json::json!({ "layer": layer, "imports": imports }),
            );
        }
        from_json(serde_json::json!({ "orbitals": orbitals, "behaviors": behaviors }))
    }

    /// `program/eval`: the program stamped and validated at the 0/0 bar, then written into the project's
    /// `orbitals/` folder; the answer is the written behavior and its traits as values.
    fn eval(
        &self,
        program: serde_json::Value,
        options: Option<&Value>,
    ) -> Result<Value, SubstrateFailure> {
        let project = std::env::current_dir().map_err(|e| failure(e.to_string()))?;
        self.eval_in(&project, program, options)
    }

    fn eval_in(
        &self,
        project: &std::path::Path,
        program: serde_json::Value,
        options: Option<&Value>,
    ) -> Result<Value, SubstrateFailure> {
        let mut prior = None;
        match options.map(to_json) {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(map)) => {
                for (key, value) in map {
                    match (key.as_str(), value) {
                        ("prior", p) => prior = Some(program_arg("program/eval prior", from_json(p).ok().as_ref())?),
                        ("workspace", serde_json::Value::String(id)) if !id.is_empty() => {
                            return Err(SubstrateFailure {
                                message: "program/eval: 1 validation issue(s): no workspace host is installed on this host".to_string(),
                                errors: vec![from_json(serde_json::json!({ "code": "PROGRAM_NO_WORKSPACE_HOST", "message": "no workspace host is installed on this host" }))?],
                            })
                        }
                        ("workspace", _) => return Err(failure("program/eval: workspace must be a non-empty id")),
                        (other, _) => return Err(failure(format!("program/eval: unsupported option \"{other}\""))),
                    }
                }
            }
            Some(_) => return Err(failure("program/eval: options must be an object")),
        }
        let checked = stamp_and_validate("program/eval", &program, prior.as_ref())?;
        let issues: Vec<serde_json::Value> = checked
            .errors
            .iter()
            .chain(checked.warnings.iter())
            .cloned()
            .collect();
        let stamped = match checked.stamped {
            Some(text) if checked.valid && issues.is_empty() => text,
            _ => {
                let messages: Vec<String> = issues
                    .iter()
                    .filter_map(|i| {
                        i.get("message")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                    })
                    .collect();
                return Err(SubstrateFailure {
                    message: format!(
                        "program/eval: {} validation issue(s): {}",
                        issues.len(),
                        messages.join("; ")
                    ),
                    errors: issues
                        .into_iter()
                        .map(from_json)
                        .collect::<Result<_, _>>()?,
                });
            }
        };
        let written: serde_json::Value = orbital_core::json_value::from_json_str(&stamped)
            .map_err(|e| failure(format!("program/eval: stamped program does not parse: {e}")))?;
        let name = written
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let target = project.join("orbitals");
        std::fs::create_dir_all(&target).map_err(|e| failure(e.to_string()))?;
        std::fs::write(
            target.join(format!("{name}.orb")),
            serde_json::to_string_pretty(&written).map_err(|e| failure(e.to_string()))?,
        )
        .map_err(|e| failure(e.to_string()))?;
        let behavior = format!("./orbitals/{name}");
        let traits: Vec<serde_json::Value> = written
            .get("orbitals")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|o| {
                o.get("traits")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|t| {
                t.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(|n| serde_json::json!({ "behavior": behavior, "trait": n }))
            })
            .collect();
        from_json(
            serde_json::json!({ "behavior": behavior, "traits": traits, "value": { "behavior": behavior } }),
        )
    }

    /// `program/step`: each request `{orbital, trait, from, event, payload}` played against the program in one
    /// kernel run, from its own `from` state; each answered as asked with the circuit it ran. `options.render`
    /// adds each request's rendered slots, walked by the render probe against the desktop renderer.
    fn step(
        &self,
        program: serde_json::Value,
        requests: Option<&Value>,
        options: Option<&Value>,
        reads: &orbital_core::read_set::ReadRecorder,
    ) -> Result<Value, SubstrateFailure> {
        let op = "program/step";
        let requests = match requests.map(to_json) {
            Some(serde_json::Value::Array(requests)) => requests,
            _ => return Err(failure(format!("{op}: expected a list of requests"))),
        };
        let raw = match options.map(to_json).as_ref().and_then(|o| o.get("report")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::String(r)) if r == "raw" => true,
            Some(other) => return Err(failure(format!("{op}: options.report must be \"raw\", not {other}"))),
        };
        // A raw request is an `orb execute --steps` step: the kernel dispatch from the held state, no `from` to check.
        let required: &[&str] = if raw { &["trait"] } else { &["orbital", "trait", "from"] };
        for r in &requests {
            for key in required.iter().copied() {
                if !r.get(key).is_some_and(serde_json::Value::is_string) {
                    return Err(failure(format!("{op}: each request needs a {key}")));
                }
            }
            match (r.get("event").is_some_and(|v| !v.is_null()), r.get("tick").is_some_and(|v| !v.is_null())) {
                (true, true) => return Err(failure(format!("{op}: a request names an event or a tick, not both"))),
                (false, false) => return Err(failure(format!("{op}: each request needs an event or a tick"))),
                (true, false) if !r["event"].is_string() => return Err(failure(format!("{op}: each request needs a event"))),
                (false, true) if !r["tick"].is_string() => return Err(failure(format!("{op}: each request needs a tick"))),
                _ => {}
            }
            if r.get("entity").is_some_and(|e| !e.is_object()) {
                return Err(failure(format!(
                    "{op}: a request's entity must be an object of fields"
                )));
            }
            if r.get("viewer").is_some_and(|v| !v.is_null()) {
                return Err(failure(format!(
                    "{op}: a request's viewer is retired; a step names `identity`, the session's bound identity"
                )));
            }
            if r.get("identity")
                .is_some_and(|v| !v.is_object() && !v.is_null())
            {
                return Err(failure(format!(
                    "{op}: a request's identity must be an identity object or null"
                )));
            }
            if r.get("client").is_some_and(|c| !c.is_boolean() && !c.is_null()) {
                return Err(failure(format!("{op}: a request's client must be true or false")));
            }
            if r.get("settleMs").is_some_and(|n| !n.is_number()) {
                return Err(failure(format!(
                    "{op}: a request's settleMs must be a number of milliseconds"
                )));
            }
            if r.get("config").is_some_and(|c| !c.is_object()) {
                return Err(failure(format!(
                    "{op}: a request's config must be an object of knob values"
                )));
            }
            if r.get("credentials").is_some_and(|c| !c.is_object()) {
                return Err(failure(format!(
                    "{op}: a request's credentials must be an object of credential values"
                )));
            }
            if r.get("now").is_some_and(|n| !n.is_number()) {
                return Err(failure(format!(
                    "{op}: a request's now must be a number (ms since the epoch)"
                )));
            }
            if r.get("held").is_some_and(|h| !h.is_object()) {
                return Err(failure(format!(
                    "{op}: a request's held must be an object of entity name to rows"
                )));
            }
            if r.get("answers").is_some_and(|a| !a.is_array()) {
                return Err(failure(format!(
                    "{op}: a request's answers must be a list of host answers"
                )));
            }
        }
        let step_of = |r: &mut serde_json::Map<String, serde_json::Value>, take: bool| {
            let mut field = |key: &str| if take { r.remove(key) } else { r.get(key).cloned() };
            let mut step = serde_json::json!({
                "trait": field("trait").unwrap_or(serde_json::Value::Null),
                "event": field("event").unwrap_or(serde_json::Value::Null),
                "tick": field("tick").unwrap_or(serde_json::Value::Null),
                "payload": field("payload").unwrap_or(serde_json::json!({})),
            });
            for key in ["from", "entity", "config", "now", "settleMs", "identity", "session", "credentials", "answers", "client", "held"] {
                if let Some(v) = field(key) {
                    step[key] = v;
                }
            }
            step
        };
        // A raw run never reads its requests again, so their fields move into the steps instead of being copied.
        let mut requests = requests;
        let steps = serde_json::Value::Array(
            requests
                .iter_mut()
                .map(|r| match r.as_object_mut() {
                    Some(fields) => step_of(fields, raw),
                    None => serde_json::Value::Null,
                })
                .collect(),
        );
        let scratch = Scratch::new("almadar-step")?;
        let path = scratch.write("program.orb", &program.to_string())?;
        // The program's own source file, when the asker names it: its imports and `locales/` catalogs sit beside it.
        let source = match options.map(to_json).as_ref().and_then(|o| o.get("source")) {
            None | Some(serde_json::Value::Null) => path.clone(),
            Some(serde_json::Value::String(source)) => std::path::PathBuf::from(source),
            Some(other) => return Err(failure(format!("{op}: options.source must be the program's source path, not {other}"))),
        };
        let live = match options.map(to_json).as_ref().and_then(|o| o.get("live")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(other) => {
                return Err(failure(format!(
                    "{op}: options.live must be a boolean, not {other}"
                )))
            }
        };
        let memory_store = match options.map(to_json).as_ref().and_then(|o| o.get("store")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::String(store)) if store == "memory" => true,
            Some(other) => return Err(failure(format!("{op}: options.store must be \"memory\", not {other}"))),
        };
        let cost = match options.map(to_json).as_ref().and_then(|o| o.get("cost")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(other) => {
                return Err(failure(format!(
                    "{op}: options.cost must be a boolean, not {other}"
                )))
            }
        };
        let entity_after = match options.map(to_json).as_ref().and_then(|o| o.get("entityAfter")) {
            None | Some(serde_json::Value::Null) => !live,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(other) => return Err(failure(format!("{op}: options.entityAfter must be a boolean, not {other}"))),
        };
        if memory_store && live {
            return Err(failure(format!("{op}: options.store \"memory\" keeps a replay's rows in memory; a live run uses the program's own store")));
        }
        let resolving = orbital_core::read_set::ReadRecorder::new();
        resolving.begin();
        let taken = orbital_core::machine_facts::taken();
        let report = run_cascade(&path, &source, &steps, CascadeOptions { live, cost, keep_states: raw, memory_store, entity_after }, &resolving);
        reads.replay_outside(&resolving.end(), &scratch.0);
        if live || cost || orbital_core::machine_facts::taken() != taken {
            reads.note_unrepeatable("program/step: a fact of this machine");
        }
        let report = report
        .map_err(|e| failure(format!("{op}: {e}")))?;
        if raw {
            return from_json(serde_json::to_value(report).map_err(|e| failure(format!("{op}: {e}")))?);
        }
        let render = match options.map(to_json).as_ref().and_then(|o| o.get("render")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(other) => {
                return Err(failure(format!(
                    "{op}: options.render must be a boolean, not {other}"
                )))
            }
        };
        let render_props = match options.map(to_json).as_ref().and_then(|o| o.get("renderProps")) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(other) => {
                return Err(failure(format!(
                    "{op}: options.renderProps must be a boolean, not {other}"
                )))
            }
        };
        if render_props && !render {
            return Err(failure(format!(
                "{op}: options.renderProps adds props to the render facts, so it needs options.render: true"
            )));
        }
        let renderer = if render {
            reads.note_unrepeatable("program/step: a drawing");
            let mut schema = resolve_with_step_config_at(&path, &source, steps.as_array().map(Vec::as_slice).unwrap_or_default())
                .map_err(|e| failure(format!("{op}: {e}")))?;
            if memory_store {
                without_store_drivers(&mut schema);
            }
            let target = crate::utils::desktop::target()
                .map_err(|e| failure(format!("{op}: options.render: {e}")))?;
            Some((schema, target))
        } else {
            None
        };
        let typed: Vec<orbital_core::program_machine::PlayRequest> =
            orbital_core::json_value::from_json_value(&serde_json::Value::Array(requests))
                .map_err(|e| failure(format!("{op}: {e}")))?;
        let mut played = orbital_core::step_replay::played_steps(&typed, &report)
            .map_err(|r| failure(format!("{op}: {}", r.error)))?;
        if let Some((schema, target)) = &renderer {
            for step in &mut played {
                let slots = orbital_core::client::render_probe::played_render_facts(
                    schema,
                    orbital_core::client::render_probe::PlayedRequest {
                        trait_name: &step.trait_name,
                        from: &step.from,
                        event: step.event(),
                        payload: step.payload.clone(),
                        seed: orbital_core::client::render_probe::StepSeed {
                            entity: step.seeds.entity.as_ref(),
                            identity: step.seeds.identity.as_ref().and_then(Option::as_ref),
                            ..Default::default()
                        },
                    },
                    target,
                    render_props,
                    |s, _| orbital_core::client::render_probe::probe_kernel(s),
                )
                .map_err(|e| failure(format!("{op}: render: {e}")))?;
                step.result.rendered = Some(slots);
            }
        }
        serialized(&played)
    }
}

const LAYOUT_STRATEGIES: [&str; 5] = ["sidebar", "tabs", "dashboard", "wizard-flow", "single"];

/// The option keys `program/compose` runs; the operator table declares the same set.
const COMPOSE_OPTION_KEYS: [&str; 4] = ["appName", "layout", "theme", "overrides"];

impl ProgramHost {
    /// `program/compose`: the programs, in order, as one app program (`orbital_compiler::composition::compose_programs`).
    fn compose(&self, args: &[Value]) -> Result<Value, SubstrateFailure> {
        let op = "program/compose";
        let Some(Value::Array(list)) = args.first() else {
            return Err(failure("program/compose: expected a list of programs"));
        };
        let programs = list
            .as_boxed()
            .unwrap_or_default()
            .iter()
            .map(|p| program_value_arg(op, Some(p)))
            .collect::<Result<Vec<_>, _>>()?;
        let options = args
            .get(1)
            .map(to_json)
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| failure("program/compose: options must be an object with an appName"))?;
        let (mut app_name, mut layout, mut theme, mut overrides) = (None, None, None, None);
        for (key, value) in options.as_object().into_iter().flatten() {
            if !COMPOSE_OPTION_KEYS.contains(&key.as_str()) {
                return Err(failure(format!("program/compose: unsupported option \"{key}\"")));
            }
            match (key.as_str(), value.as_str()) {
                ("overrides", _) => overrides = Some(from_json(value.clone())?),
                ("appName", Some(v)) if !v.is_empty() => app_name = Some(v.to_string()),
                ("theme", Some(v)) => theme = (!v.is_empty()).then(|| v.to_string()),
                ("layout", v) => match v.filter(|l| LAYOUT_STRATEGIES.contains(l)) {
                    Some(l) => layout = Some(l.to_string()),
                    None => {
                        return Err(failure(format!(
                            "program/compose: layout must be one of {}",
                            LAYOUT_STRATEGIES.join(", ")
                        )))
                    }
                },
                _ => {
                    return Err(failure(format!(
                        "program/compose: option \"{key}\" is not a string"
                    )))
                }
            }
        }
        let app_name = app_name
            .ok_or_else(|| failure("program/compose: options must name the app (appName)"))?;
        let mut carried = orbital_core::ValueMap::new();
        let mut lazy_source: Option<Value> = None;
        for program in list.as_boxed().unwrap_or_default() {
            let Value::Object(fields) = program else { continue };
            if let Some(source) = fields.get("lazySource").filter(|s| !matches!(s, Value::Null)) {
                match &lazy_source {
                    Some(held) if held != source => {
                        return Err(failure("program/compose: two programs name different lazySource behaviors".to_string()))
                    }
                    _ => lazy_source = Some(source.clone()),
                }
            }
            let Some(Value::Object(lazy)) = fields.get("lazyPrograms") else { continue };
            for (file, child) in lazy.iter() {
                match carried.get(file) {
                    Some(held) if held != child => {
                        return Err(failure(format!("program/compose: two programs carry different lazy programs for `{file}`")))
                    }
                    _ => {
                        carried.insert(file.clone(), child.clone());
                    }
                }
            }
        }
        let now = orbital_core::runtime::mock_random::iso_from_ms(
            orbital_core::time_util::now_millis() as f64,
        );
        let load = |from: &str| {
            reflect::source_value_of(from)
                .map_err(|e| format!("behavior/source: {e}"))
        };
        let schema = orbital_compiler::composition::compose_programs(
            programs,
            &app_name,
            layout.as_deref(),
            theme.as_deref(),
            overrides.as_ref(),
            &now,
            &load,
        )
        .map_err(|e| failure(format!("{op}: {e}")))?;
        release_transients();
        match schema {
            Value::Object(mut fields) if !carried.is_empty() || lazy_source.is_some() => {
                if !carried.is_empty() {
                    fields.insert("lazyPrograms".into(), Value::object(carried));
                }
                if let Some(source) = lazy_source {
                    fields.insert("lazySource".into(), source);
                }
                Ok(Value::Object(fields))
            }
            schema => Ok(schema),
        }
    }
}

/// The ops that lower, resolve or validate whole programs: each builds transient program forms the allocator would
/// otherwise keep mapped, so their freed pages go back to the OS once the op has answered.
fn releases_after(op: &str) -> bool {
    matches!(op, "behavior/catalog" | "behavior/describe" | "behavior/resolve" | "behavior/source" | "program/validate")
}

impl SubstrateHandler for ProgramHost {
    fn held_bytes(&self) -> u64 {
        super::dev::resolved_cache_bytes()
    }

    fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
        self.run_reading(op, args, &orbital_core::read_set::ReadRecorder::new())
    }

    fn resolved_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), SubstrateFailure> {
        let answer = resolved_program(Path::new(path)).map_err(|e| failure(format!("program/open: {e}")));
        release_transients();
        answer
    }
}

/// The program host of a command whose answer may be kept: what each op reads is recorded on `reads`.
pub(crate) struct RecordedProgramHost {
    pub(crate) reads: orbital_core::read_set::ReadRecorder,
    /// Ops begun and not ended.
    pub(crate) running: std::sync::atomic::AtomicUsize,
}

impl SubstrateHandler for RecordedProgramHost {
    fn held_bytes(&self) -> u64 {
        ProgramHost.held_bytes()
    }

    fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
        // Ops run side by side, and a recording is one thread of control: each has its own, counted into the command's.
        self.running.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let reads = orbital_core::read_set::ReadRecorder::new();
        reads.begin();
        let answer = ProgramHost.run_reading(op, args, &reads);
        if answer.is_err() {
            reads.note_unrepeatable("a program op that failed");
        }
        self.reads.replay(&reads.end());
        self.running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        answer
    }

    fn follows_reads(&self, _op: &str) -> bool {
        true
    }

    fn resolved_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), SubstrateFailure> {
        self.reads.note_unrepeatable("program/open");
        ProgramHost.resolved_program(path)
    }
}

impl ProgramHost {
    fn run_reading(&self, op: &str, args: &[Value], reads: &orbital_core::read_set::ReadRecorder) -> Result<Value, SubstrateFailure> {
        // The kernel's `judgedPath` is read in place of `behavior`, and is no part of the value answered about.
        let mut value = match op {
            "behavior/describe" | "behavior/source" | "behavior/resolve" => args.first().map(to_json).unwrap_or_default(),
            _ => serde_json::Value::Null,
        };
        let judged = value.as_object_mut().and_then(|fields| fields.remove("judgedPath"));
        let answer = match (judged.as_ref().and_then(serde_json::Value::as_str), value.get("behavior").and_then(serde_json::Value::as_str)) {
            (Some(judged), Some(written)) => from_json(value.clone()).and_then(|stripped| {
                let mut args = args.to_vec();
                args[0] = stripped;
                reflect::with_judged(written, judged.to_string(), || self.run_op(op, &args, reads))
            }),
            _ => self.run_op(op, args, reads),
        };
        if releases_after(op) {
            release_transients();
        }
        answer
    }

    /// The program named by an op's `path` option counted as read, with every file its resolution reads.
    fn note_program(args: &[Value], reads: &orbital_core::read_set::ReadRecorder) {
        let path = args.get(1).map(to_json).and_then(|options| options.get("path").and_then(serde_json::Value::as_str).map(PathBuf::from));
        if let Some(path) = path {
            reads.note(&path);
            if super::dev::resolved_file_in(&path, false, reads).is_err() {
                reads.note_unrepeatable("a program that did not resolve");
            }
        }
    }

    /// Answers `op`, its reads counted on `reads`; an op whose reads are not followed is counted as one no later check covers.
    fn run_op(&self, op: &str, args: &[Value], reads: &orbital_core::read_set::ReadRecorder) -> Result<Value, SubstrateFailure> {
        match op {
            "program/read" if option_flag(args.get(1), "resolve") == Some(true) => {
                Self::note_program(args, reads);
                let answer = self.answer_op(op, args, reads);
                let mut guests = Vec::new();
                if let Ok(Value::Object(fields)) = &answer {
                    fields.get("program").into_iter().for_each(|program| guest_specs(program, &mut guests));
                }
                let options = args.get(1).map(to_json).unwrap_or_default();
                if option_flag(args.get(1), "guests") == Some(true) && !guests.is_empty() || options.get("guestPaths").is_some() || options.get("output").is_some() {
                    reads.note_unrepeatable("program/read: the guests a program opens, or a written file");
                }
                answer
            }
            "program/read" if option_flag(args.get(1), "references") == Some(true) || (option_flag(args.get(1), "stamp") == Some(true) && args.get(1).map(to_json).is_some_and(|o| ["prior", "imports", "output"].iter().all(|k| o.get(*k).is_none()))) => {
                Self::note_program(args, reads);
                self.answer_op(op, args, reads)
            }
            "program/read" if args.len() == 1 || option_flag(args.get(1), "findings") == Some(true) => self.answer_op(op, args, reads),
            "program/prove" | "program/os-grants" => {
                Self::note_program(args, reads);
                self.answer_op(op, args, reads)
            }
            "program/validate" if option_flag(args.get(1), "report") == Some(true) => self.answer_op(op, args, reads),
            "program/step" => self.answer_op(op, args, reads),
            _ => {
                reads.note_unrepeatable(op);
                self.answer_op(op, args, reads)
            }
        }
    }

    fn answer_op(&self, op: &str, args: &[Value], reads: &orbital_core::read_set::ReadRecorder) -> Result<Value, SubstrateFailure> {
        match op {
            "program/read" => {
                let inspection = ProgramReadInspection::read(args.get(1)).map_err(refused)?;
                let modes = read_modes(&inspection);
                match args.first() {
                    Some(Value::String(_)) if modes.len() > 1 => Err(failure(format!(
                        "program/read: unsupported option \"{}\" with `{}`: one of inspect, loaded, embeds, resolve, stamp, references, findings per call",
                        modes[1],
                        modes[0]
                    ))),
                    Some(Value::String(text)) if inspection.inspect == Some(true) => {
                        let options = to_json(&args[1]);
                        super::program_inspect::inspect(text, &options).and_then(from_json)
                    }
                    Some(Value::String(text)) if inspection.loaded == Some(true) => {
                        super::program_inspect::loaded(text, &to_json(&args[1])).and_then(from_json)
                    }
                    Some(Value::String(text)) if inspection.embeds == Some(true) => {
                        let embeds = orbital_lolo::embeds::inline_embeds(text)
                            .map_err(|e| failure(format!("program/read: {e}")))?;
                        serialized(&embeds)
                    }
                    Some(Value::String(text)) if inspection.findings == Some(true) => {
                        let found: Vec<serde_json::Value> = crate::utils::validation::source_findings(text)
                            .into_iter()
                            .map(|f| {
                                serde_json::json!({
                                    "code": f.code,
                                    "path": f.path,
                                    "message": f.message,
                                    "suggestion": f.suggestion.unwrap_or_default(),
                                    "severity": "warning",
                                })
                            })
                            .collect();
                        from_json(serde_json::Value::Array(found))
                    }
                    Some(Value::String(_)) if inspection.resolve == Some(true) => Self::read_resolved(&inspection),
                    Some(Value::String(_)) if inspection.references == Some(true) => {
                        Self::read_references(&to_json(&args[1]), &inspection)
                    }
                    Some(Value::String(_)) if inspection.stamp == Some(true) => Self::read_stamped(&to_json(&args[1]), &inspection),
                    Some(Value::String(text)) => self.read(text, reads),
                    _ => Err(failure("program/read: expected .lolo text")),
                }
            }
            "program/print" if has_option(args.get(1), "target") => Self::print_target(&to_json(&args[1])),
            "program/print" => match PrintSource::of(args.get(1))? {
                Some(source) => source.print(),
                None => self.print(program_arg(op, args.first())?),
            },
            "program/prove" => Self::prove(args),
            "program/os-grants" => Self::os_grants(args),
            "program/validate" if option_flag(args.get(1), "report") == Some(true) => Self::validation_report(&to_json(&args[1]), reads),
            "program/validate" => self.validate(program_arg(op, args.first())?, args.get(1)),
            "behavior/catalog" => Self::catalog(args.first(), args.get(1)),
            "behavior/describe" => Self::describe(op, args.first(), args.get(1)),
            "behavior/packages" => Self::packages(),
            "behavior/source" => Self::source(op, args.first(), args.get(1)),
            "behavior/resolve" if option_flag(args.get(1), "expects") == Some(true) => {
                let spec = Self::behavior_of(op, args.first())?;
                let derived = reflect::expectations(&spec).map_err(|e| failure(format!("{op}: {e}")))?;
                from_json(derived)
            }
            "behavior/resolve" if option_flag(args.get(1), "path") == Some(true) => {
                let spec = Self::behavior_of(op, args.first())?;
                match which(&spec).map_err(|e| failure(format!("{op}: {e}")))? {
                    Ok((path, owner)) => from_json(serde_json::json!({ "path": path.display().to_string(), "owner": owner })),
                    Err(refusal) => Err(failure(format!("{op}: {refusal}"))),
                }
            }
            "behavior/resolve" if args.get(1).map(to_json).is_some_and(|o| o.get("lazy").is_some()) => {
                let behavior = Self::behavior_of(op, args.first())?;
                let options = args.get(1).map(to_json).unwrap_or_default();
                let file = options["lazy"].as_str().ok_or_else(|| failure(format!("{op}: `lazy` is the lazy page's file")))?;
                self.resolve_lazy_behavior(&behavior, file, option_flag(args.get(1), "splitPages") == Some(true))
            }
            "behavior/resolve" => self.resolve_behavior(&Self::behavior_of(op, args.first())?, option_flag(args.get(1), "splitPages") == Some(true)),
            "program/compose" => self.compose(args),
            "program/eval" if has_option(args.get(1), "generate") => Self::eval_generate(&to_json(&args[1])),
            "program/eval" => self.eval(program_arg(op, args.first())?, args.get(1)),
            "program/step" => self.step(program_arg(op, args.first())?, args.get(1), args.get(2), reads),
            "behavior/dependencies" => self.dependencies(program_arg(op, args.first())?),
            other => Err(failure(format!(
                "{other}: not an op the native program host answers"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn whole_program_ops_return_their_freed_memory_and_cheap_ones_do_not() {
        for op in ["behavior/catalog", "behavior/describe", "behavior/resolve", "behavior/source", "program/validate"] {
            assert!(releases_after(op), "{op}");
        }
        for op in ["behavior/packages", "program/print", "program/os-grants"] {
            assert!(!releases_after(op), "control: {op}");
        }
    }

    use super::*;

    const NOTE: &str = r#"app note-pad [
  version: "1.0.0",
  description: "One note."
]

orbital NoteOrbital {
  entity Note [runtime] {
    id : string!
    text : string = ""
  }

  trait NoteView -> Note {
    initial: idle

    state idle {
      INIT -> idle
        (set @entity.text "hello")
        (render-ui main { type: "typography", content: @entity.text })
    }
  }

  page "/" -> NoteView
}
"#;

    /// The canonical `.orb` text of `source`: the bytes `orb emit orb --output <file>` writes, from the live `orb_value` path.
    fn orb_text(source: &str, source_path: &str) -> String {
        let value = orb_value(source, source_path, &Default::default()).unwrap();
        serde_json::to_string_pretty(&orbital_core::util::canonical_json(&value)).unwrap()
    }

    fn json(value: &Value) -> serde_json::Value {
        to_json(value)
    }

    #[test]
    fn read_keeps_a_record_literals_author_key_order() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let probe = r#"app order-probe [ version: "1.0.0" ]
orbital O {
  entity E [runtime] {
    id : string!
  }
  trait T -> E {
    initial: a
    state a {
      INIT -> a
        (log (json/stringify { zeta: 1, alpha: 2, mid: 3 }))
    }
  }
}
"#;
        let read = |text: &str| serde_json::to_string(&json(&ProgramHost.run("program/read", &[Value::String(text.to_string().into())]).expect("reads"))).unwrap();
        let text = read(probe);
        let (z, a, m) = (text.find("\"zeta\"").unwrap(), text.find("\"alpha\"").unwrap(), text.find("\"mid\"").unwrap());
        assert!(z < a && a < m, "author order zeta, alpha, mid: {text}");
        let control = read(&probe.replace("{ zeta: 1, alpha: 2, mid: 3 }", "{ alpha: 2, mid: 3, zeta: 1 }"));
        let (z, a, m) = (control.find("\"zeta\"").unwrap(), control.find("\"alpha\"").unwrap(), control.find("\"mid\"").unwrap());
        assert!(a < m && m < z, "control: the other author order is kept too: {control}");
    }

    #[test]
    fn read_lowers_text_to_the_program_emit_orb_prints_and_print_writes_it_back() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = host
            .run("program/read", &[Value::String(NOTE.to_string().into())])
            .expect("reads");
        let as_json = json(&program);
        assert_eq!(as_json["name"], "note-pad");
        let expected: serde_json::Value =
            orbital_core::json_value::from_json_str(&orb_text(NOTE, "note.lolo")).unwrap();
        assert_eq!(
            as_json,
            json(&from_json(expected).unwrap()),
            "the value `orb emit orb` prints, as a kernel value"
        );
        let printed = host.run("program/print", &[program]).expect("prints");
        let Value::String(text) = printed else {
            panic!("text")
        };
        assert!(
            text.contains("note-pad") && text.contains("NoteView"),
            "{text}"
        );
    }

    #[test]
    fn read_with_embeds_lists_each_inline_embed_and_control_none_without_one() {
        let source = "app a [version: \"1.0.0\"]\norbital O {\n  uses Button from \"std/behaviors/std-button\"\n  entity E [runtime] {\n    id : string!\n  }\n  trait V -> E {\n    initial: idle\n    state idle {\n      INIT -> idle\n        (render-ui main <Button.traits.ButtonRender label={\"Go\"} />)\n    }\n  }\n}\n";
        let options = from_json(serde_json::json!({ "embeds": true })).unwrap();
        let embeds = json(&ProgramHost.run("program/read", &[Value::string(source), options.clone()]).expect("reads"));
        assert_eq!(embeds.as_array().map(Vec::len), Some(1), "{embeds}");
        assert_eq!(embeds[0]["behavior"], "Button.traits.ButtonRender");
        let none = json(&ProgramHost.run("program/read", &[Value::string(NOTE), options]).expect("reads"));
        assert_eq!(none, serde_json::json!([]));
    }

    #[test]
    fn read_with_resolve_answers_what_orb_resolve_prints() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        let expected = resolved_read(&file, None).map(|r| r.text).expect("orb resolve");
        assert_eq!(answer["text"], serde_json::Value::String(expected.clone()));
        assert_eq!(answer["program"], orbital_core::json_value::program_from_json::<serde_json::Value>(expected.as_bytes()).unwrap());
    }

    const OWNERS: &str = "app owners-read [\n  version: \"1.0.0\"\n]\n\norbital Shop {\n  entity Cart [runtime] {\n    id : string!\n  }\n\n  trait View -> Cart {\n    initial: idle\n    state idle {\n      GO -> idle\n        (emit ASK { })\n    }\n    emits {\n      ASK -> external { }\n    }\n  }\n\n  trait Desk -> Cart {\n    initial: idle\n    state idle {\n      INIT -> booted\n        (emit WORK { key: \"r1\" })\n      ASK -> idle\n        (emit WORK { key: \"r1\" })\n    }\n    state booted {\n      INIT -> booted\n      ASK -> booted\n    }\n    emits {\n      WORK -> external { key : string! }\n    }\n    listens {\n      View.ASK -> ASK\n    }\n  }\n\n  trait Line -> Cart {\n    initial: idle\n    state idle {\n      WORK -> idle\n    }\n    listens {\n      Desk.WORK -> WORK per @payload.key\n    }\n  }\n\n  page boot as Back -> Desk, Line\n  page \"/\" as Home -> View\n}\n";

    // P-058 owner ruling 2026-12-01: the lint index reads each trait's owner class and the delivery edges from the kernel.
    #[test]
    fn read_with_resolve_and_owners_answers_the_kernels_owners_fact_without_running_the_program() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("owners.lolo");
        std::fs::write(&file, OWNERS).unwrap();
        let read = |options: serde_json::Value| ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()]);
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "owners": true, "path": file.display().to_string() })).expect("resolves"));
        let owner = |name: &str| answer["owners"]["traits"].as_array().expect("owners.traits").iter().find(|t| t["trait"] == name).unwrap_or_else(|| panic!("no {name}: {answer}"))["owner"].clone();
        assert_eq!((owner("View"), owner("Desk"), owner("Line")), (serde_json::json!("session"), serde_json::json!("shared"), serde_json::json!("row")));
        let schema = super::super::dev::resolved_file(&file).expect("resolves").schema().clone();
        assert_eq!(answer["owners"], json(&owners_fact_of(schema).expect("registers")), "the kernel's own fact, one shape");
        let plain = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() })).expect("resolves"));
        assert!(plain.get("owners").is_none(), "control: no option, no owners: {plain}");
        let refused = read(serde_json::json!({ "resolve": true, "owners": true, "path": file.display().to_string() })).unwrap_err();
        assert!(refused.message.contains("`owners` answers with `text: false`"), "{}", refused.message);
    }

    // S-W1 (G-CROSS-959): the client-oracle lint reads the gate's own origin table through the lint input's door.
    #[test]
    fn read_with_resolve_and_origin_answers_the_kernels_client_origin_table() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("origin.lolo");
        let input = "emits {\n      ASK -> external { }\n    }\n    listens {\n      GO -> input { }\n    }\n  }";
        std::fs::write(&file, OWNERS.replacen("emits {\n      ASK -> external { }\n    }\n  }", input, 1)).unwrap();
        let read = |options: serde_json::Value| ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()]);
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "origin": true, "path": file.display().to_string() })).expect("resolves"));
        let entries = answer["origin"]["entries"].as_array().unwrap_or_else(|| panic!("origin.entries: {answer}"));
        assert!(entries.iter().any(|e| e["trait"] == "View" && e["event"] == "GO"), "the declared input is a client's: {answer}");
        assert!(!entries.iter().any(|e| e["trait"] == "Line"), "a row trait nobody may send to is absent: {answer}");
        let schema = super::super::dev::resolved_file(&file).expect("resolves").schema().clone();
        assert_eq!(answer["origin"], json(&registered_kernel(schema).expect("registers").client_origin_fact()), "the gate's own table, one shape");
        let plain = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() })).expect("resolves"));
        assert!(plain.get("origin").is_none(), "control: no option, no origin: {plain}");
        let refused = read(serde_json::json!({ "resolve": true, "origin": true, "path": file.display().to_string() })).unwrap_err();
        assert!(refused.message.contains("`origin` answers with `text: false`"), "{}", refused.message);
    }

    // G-CROSS-805: the host-ask lint reads the hosts fact through the lint input's door.
    #[test]
    fn read_with_resolve_and_hosts_answers_the_programs_hosts_fact() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let read = |file: &std::path::Path, extra: serde_json::Value| {
            let mut options = serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() });
            options.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
        };
        let declared = dir.path().join("declared.lolo");
        std::fs::write(&declared, OWNERS.replacen("[\n  version: \"1.0.0\"\n]", "[version: \"1.0.0\", hosts: [web, desktop]]", 1)).unwrap();
        let answer = json(&read(&declared, serde_json::json!({ "hosts": true })).expect("resolves"));
        assert_eq!(answer["hosts"]["declared"], serde_json::json!(true), "{answer}");
        assert_eq!(answer["hosts"]["targets"], serde_json::json!(["web", "desktop"]), "{answer}");
        let bare = dir.path().join("bare.lolo");
        std::fs::write(&bare, OWNERS).unwrap();
        let answer = json(&read(&bare, serde_json::json!({ "hosts": true })).expect("resolves"));
        assert_eq!(answer["hosts"]["declared"], serde_json::json!(false), "no header, nothing declared: {answer}");
        assert_eq!(answer["hosts"]["targets"].as_array().map(Vec::len), Some(6), "{answer}");
        let plain = json(&read(&bare, serde_json::json!({})).expect("resolves"));
        assert!(plain.get("hosts").is_none(), "control: no option, no hosts: {plain}");
        let refused = ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "hosts": true, "path": bare.display().to_string() })).unwrap()]).unwrap_err();
        assert!(refused.message.contains("`hosts` answers with `text: false`"), "{}", refused.message);
    }

    const CLIENT_DROPPED_B: &str = "app b [\n  version: \"1.0.0\"\n]\n\norbital Assistant {\n  entity Note [runtime] {\n    id : string!\n  }\n\n  trait Navigate -> Note {\n    initial: idle\n    state idle {\n      INIT -> idle\n    }\n  }\n\n  trait Serve -> Note {\n    initial: idle\n    state idle {\n      INIT -> idle\n    }\n  }\n\n  page \"/assistant\" as AssistantPage -> Navigate\n  page http { host: \"0.0.0.0\", port: 8080, path: \"/\" } as Api -> Serve\n}\n";

    fn client_dropped_program(omit: bool) -> String {
        let omitted = if omit { "  omit { \"/assistant\" }\n" } else { "" };
        format!("app a [\n  version: \"1.0.0\"\n]\n\nuses B from \"./b\"\n\norbital Assistant = B.orbitals.Assistant {{\n{omitted}}}\n\norbital Shell {{\n  entity Home [runtime] {{\n    id : string!\n  }}\n\n  trait HomeView -> Home {{\n    initial: idle\n    state idle {{\n      INIT -> idle\n    }}\n  }}\n\n  page \"/\" as HomePage -> HomeView, Navigate\n}}\n")
    }

    // G-CROSS-1139: a page that lists a trait of an orbital whose route pages an `omit {}` removed keeps that trait in the client program.
    #[test]
    fn client_dropped_is_empty_when_a_page_lists_a_trait_of_an_omitted_orbital() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("b.lolo"), CLIENT_DROPPED_B).unwrap();
        let read = |omit: bool, file: &str| {
            let path = dir.path().join(file);
            std::fs::write(&path, client_dropped_program(omit)).unwrap();
            json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "text": false, "clientDropped": true, "path": path.display().to_string() })).unwrap()]).expect("resolves"))
        };
        let omitted = read(true, "a.lolo");
        let listed = omitted["program"]["orbitals"].as_array().unwrap().iter().flat_map(|o| o["pages"].as_array().cloned().unwrap_or_default()).any(|p| p["name"] == "HomePage" && p["traits"].as_array().is_some_and(|t| t.iter().any(|r| r["ref"].as_str().is_some_and(|n| n.ends_with("Navigate")))));
        assert!(listed, "the page still lists the omitted orbital's trait: {omitted}");
        let dropped = omitted["clientDropped"].as_array().unwrap_or_else(|| panic!("clientDropped: {omitted}"));
        assert!(dropped.is_empty(), "the client program keeps the listed trait: {omitted}");
        let plain = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "text": false, "path": dir.path().join("a.lolo").display().to_string() })).unwrap()]).expect("resolves"));
        assert!(plain.get("clientDropped").is_none(), "control: no option, no fact: {plain}");
    }

    #[test]
    fn client_dropped_is_empty_when_the_orbital_keeps_a_route_page() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("b.lolo"), CLIENT_DROPPED_B).unwrap();
        let path = dir.path().join("a.lolo");
        std::fs::write(&path, client_dropped_program(false)).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "text": false, "clientDropped": true, "path": path.display().to_string() })).unwrap()]).expect("resolves"));
        assert_eq!(answer["clientDropped"], serde_json::json!([]), "control: no omit, nothing dropped: {answer}");
        let refused = ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "clientDropped": true, "path": path.display().to_string() })).unwrap()]).unwrap_err();
        assert!(refused.message.contains("`clientDropped` answers with `text: false`"), "{}", refused.message);
    }

    // G-CROSS-709: the os-grants lint reads each guest a program names with `(behavior/ref ...)` and the grants it lacks.
    #[test]
    fn read_with_resolve_and_guests_answers_each_named_guest_with_its_grants_the_opener_lacks() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("guests")).unwrap();
        let guest = "app guest-shop [\n  version: \"1.0.0\",\n  env: [\"GUEST_ONLY_NAME\", \"SHARED_NAME\"]\n]\n\norbital Shop {\n  entity Cart [runtime] {\n    id : string!\n  }\n  trait View -> Cart {\n    initial: idle\n    state idle {\n      INIT -> idle\n    }\n  }\n  page \"/\" as Home -> View\n}\n";
        std::fs::write(dir.path().join("guests").join("shop.lolo"), guest).unwrap();
        let opener = |env: &str| format!("app opener [\n  version: \"1.0.0\",\n  env: [{env}]\n]\n\norbital Desk {{\n  entity Row [runtime] {{\n    id : string!\n  }}\n  trait Open -> Row {{\n    initial: idle\n    state idle {{\n      INIT -> idle\n        (log (behavior/ref \"./guests/shop\"))\n    }}\n  }}\n  page \"/\" as Home -> Open\n}}\n");
        let read = |file: &std::path::Path, extra: serde_json::Value| {
            let mut options = serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() });
            options.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
        };
        let short = dir.path().join("short.lolo");
        std::fs::write(&short, opener("\"SHARED_NAME\"")).unwrap();
        let answer = json(&read(&short, serde_json::json!({ "guests": true })).expect("resolves"));
        let guests = answer["guests"].as_array().expect("guests");
        assert_eq!(guests.len(), 1, "{answer}");
        assert_eq!(guests[0]["spec"], serde_json::json!("./guests/shop"), "{answer}");
        assert_eq!(guests[0]["grants"]["env"], serde_json::json!(["GUEST_ONLY_NAME", "SHARED_NAME"]), "{answer}");
        assert_eq!(guests[0]["missing"].as_array().map(Vec::len), Some(1), "{answer}");
        assert!(guests[0]["missing"][0].as_str().unwrap().contains("GUEST_ONLY_NAME"), "{answer}");
        let whole = dir.path().join("whole.lolo");
        std::fs::write(&whole, opener("\"SHARED_NAME\", \"GUEST_ONLY_NAME\"")).unwrap();
        let answer = json(&read(&whole, serde_json::json!({ "guests": true })).expect("resolves"));
        assert_eq!(answer["guests"][0]["missing"], serde_json::json!([]), "the opener holds every name: {answer}");
        let plain = json(&read(&whole, serde_json::json!({})).expect("resolves"));
        assert!(plain.get("guests").is_none(), "control: no option, no guests: {plain}");
        let refused = ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(serde_json::json!({ "resolve": true, "guests": true, "path": whole.display().to_string() })).unwrap()]).unwrap_err();
        assert!(refused.message.contains("`guests` answers with `text: false`"), "{}", refused.message);
    }

    // G-CROSS-1096: a runtime deploy names the releases its new host program would refuse, by the check program/open makes.
    #[test]
    fn read_with_guest_paths_answers_each_named_program_with_the_grants_the_opener_lacks() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let release = |name: &str, env: &str| {
            let file = dir.path().join(format!("{name}.lolo"));
            std::fs::write(&file, format!("app {name} [\n  version: \"1.0.0\",\n  env: [{env}]\n]\n\norbital Shop {{\n  entity Cart [runtime] {{\n    id : string!\n  }}\n  trait View -> Cart {{\n    initial: idle\n    state idle {{\n      INIT -> idle\n    }}\n  }}\n  page \"/\" as Home -> View\n}}\n")).unwrap();
            file.display().to_string()
        };
        let lacking = release("lacking", "\"DROPPED_NAME\", \"SHARED_NAME\"");
        let covered = release("covered", "\"SHARED_NAME\"");
        let spawning = dir.path().join("spawning.lolo");
        std::fs::write(&spawning, std::fs::read_to_string(&covered).unwrap().replace("app covered [", "app spawning [\n  exec: [\"git\"],")).unwrap();
        let spawning = spawning.display().to_string();
        let opener = dir.path().join("opener.lolo");
        std::fs::write(&opener, "app opener [\n  version: \"1.0.0\",\n  env: [\"SHARED_NAME\"]\n]\n\norbital Desk {\n  entity Row [runtime] {\n    id : string!\n  }\n  trait Open -> Row {\n    initial: idle\n    state idle {\n      INIT -> idle\n    }\n  }\n  page \"/\" as Home -> Open\n}\n").unwrap();
        let read = |options: serde_json::Value| ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()]);
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string(), "guestPaths": [{ "path": lacking.clone(), "env": [] }, { "path": covered.clone(), "env": [] }] })).expect("resolves"));
        let guests = answer["guests"].as_array().expect("guests");
        assert_eq!(guests.len(), 2, "one row per path, and no behavior/ref rows without guests: {answer}");
        assert_eq!(guests[0]["spec"], serde_json::json!(lacking), "{answer}");
        assert_eq!(guests[0]["missing"], serde_json::json!([]), "declared grants the open does not pass are not refused: {answer}");
        assert_eq!(guests[0]["grants"]["env"], serde_json::json!(["DROPPED_NAME", "SHARED_NAME"]), "{answer}");
        assert_eq!(guests[1]["missing"], serde_json::json!([]), "{answer}");
        let plain = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string() })).expect("resolves"));
        assert!(plain.get("guests").is_none(), "control: no option, no guests: {plain}");
        assert_eq!(guests[0]["found"], serde_json::json!(true), "{answer}");
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string(), "guestPaths": [{ "path": spawning.clone(), "env": [] }] })).expect("resolves"));
        assert_eq!(answer["guests"][0]["missing"], serde_json::json!([]), "{answer}");
        let opened = |env: &[&str]| {
            let paths = [GuestPath { path: lacking.clone(), env: env.iter().map(|n| n.to_string()).collect() }];
            json(&resolved_value_with(&opener, ReadFacts { guest_paths: &paths, ..Default::default() }).expect("resolves"))
        };
        assert_eq!(opened(&["SHARED_NAME"])["guests"][0]["missing"], serde_json::json!([]), "the opener holds the env name passed");
        let refused = opened(&["DROPPED_NAME"]);
        assert_eq!(refused["guests"][0]["missing"], serde_json::json!(["env \"DROPPED_NAME\""]), "{refused}");
        let absent = dir.path().join("absent.orb").display().to_string();
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string(), "guestPaths": [{ "path": absent.clone(), "env": [] }] })).expect("an absent release is answered"));
        assert_eq!(answer["guests"][0]["found"], serde_json::json!(false), "{answer}");
        assert_eq!(answer["guests"][0]["missing"], serde_json::json!([]), "{answer}");
        let broken = dir.path().join("broken.orb");
        std::fs::write(&broken, "{ not a program").unwrap();
        let broken = broken.display().to_string();
        let unread = read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string(), "guestPaths": [{ "path": broken.clone(), "env": [] }] })).unwrap_err();
        assert!(unread.message.contains(&broken), "a release that is there but does not read fails the call, naming it: {}", unread.message);
        let relative = read(serde_json::json!({ "resolve": true, "text": false, "path": opener.display().to_string(), "guestPaths": [{ "path": "apps/x/current/app.orb", "env": [] }] })).unwrap_err();
        assert!(relative.message.contains("not an absolute path"), "{}", relative.message);
        let with_text = read(serde_json::json!({ "resolve": true, "path": opener.display().to_string(), "guestPaths": [{ "path": covered, "env": [] }] })).unwrap_err();
        assert!(with_text.message.contains("`guestPaths` answers with `text: false`"), "{}", with_text.message);
    }

    // K2 (EXEC-LOAD-3): the corpus count reads the kernel's check at load through the door the lint input already uses.
    #[test]
    fn read_with_resolve_and_load_check_answers_the_kernels_findings_without_registering() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("checked.lolo");
        std::fs::write(&file, OWNERS.replacen("id : string!\n  }", "id : string!\n    seenAt : instant! = 0\n  }", 1)).unwrap();
        let read = |options: serde_json::Value| ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()]);
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "loadCheck": true, "path": file.display().to_string() })).expect("resolves"));
        let root = &answer["loadCheck"][0];
        let schema = super::super::dev::resolved_file(&file).expect("resolves").schema().clone();
        assert_eq!(root["program"], serde_json::json!(schema.name));
        let findings = root["findings"].as_array().expect("findings");
        assert!(findings.iter().any(|f| f["code"] == "ORB_LOAD_DEFAULT_MISFIT" && f["field"] == "seenAt"), "{answer}");
        assert_eq!(root["findings"], serde_json::to_value(orbital_core::runtime::kernel::load_check::check(&schema)).unwrap(), "the kernel's own check, one shape");
        let plain = json(&read(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() })).expect("resolves"));
        assert!(plain.get("loadCheck").is_none(), "control: no option, no findings: {plain}");
        let refused = read(serde_json::json!({ "resolve": true, "loadCheck": true, "path": file.display().to_string() })).unwrap_err();
        assert!(refused.message.contains("`loadCheck` answers with `text: false`"), "{}", refused.message);
    }

    #[test]
    fn read_with_resolve_and_owners_answers_the_owners_fact_of_a_program_with_a_load_finding() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("flawed.lolo");
        std::fs::write(&file, OWNERS.replacen("id : string!\n  }", "id : string!\n    seenAt : instant! = 0\n  }", 1)).unwrap();
        let read = |options: serde_json::Value| ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()]);
        let answer = json(&read(serde_json::json!({ "resolve": true, "text": false, "owners": true, "loadCheck": true, "path": file.display().to_string() })).expect("resolves"));
        let schema = super::super::dev::resolved_file(&file).expect("resolves").schema().clone();
        assert!(!orbital_core::runtime::kernel::load_check::check(&schema).is_empty(), "the program has a load finding");
        assert!(answer["loadCheck"][0]["findings"].as_array().is_some_and(|f| !f.is_empty()), "{answer}");
        assert_eq!(answer["owners"], json(&owners_fact_of(schema).expect("registers")), "the owners fact is still answered");
        assert!(answer["owners"]["traits"].as_array().is_some_and(|t| t.len() == 3), "{answer}");
    }

    #[test]
    fn c82_the_register_only_kernel_runs_the_load_check() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let found = |name: &str, source: String| {
            let file = dir.path().join(name);
            std::fs::write(&file, source).unwrap();
            let schema = super::super::dev::resolved_file(&file).expect("resolves").schema().clone();
            let tables = json(&registered_kernel(schema).expect("registers").tables_fact());
            tables.as_array().unwrap().iter().find(|t| t["table"] == "loadCheckFindings").expect("counted")["entries"].as_f64().unwrap()
        };
        assert!(found("flawed.lolo", OWNERS.replacen("id : string!\n  }", "id : string!\n    seenAt : instant! = 0\n  }", 1)) > 0.0);
        assert_eq!(found("clean.lolo", OWNERS.to_string()), 0.0, "control: a clean program counts nothing");
    }

    #[test]
    fn read_with_resolve_says_whether_the_source_was_already_resolved() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE.replacen("app note-pad [", "app note-pad [\n  locales: [en, ar],", 1)).unwrap();
        let resolved_file = dir.path().join("note.orb");
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let read = |file: &std::path::Path, output: &std::path::Path| {
            let options = from_json(serde_json::json!({ "resolve": true, "path": file.display().to_string(), "output": output.display().to_string() })).unwrap();
            json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"))
        };
        let authored = read(&source, &resolved_file);
        assert_eq!(authored["loadedResolved"], false, "a .lolo is authored: {authored}");
        let resolved = read(&resolved_file, &out.join("again.orb"));
        assert_eq!(resolved["loadedResolved"], true, "a resolved .orb is loaded as it is: {resolved}");
        assert!(!out.join("again.orb").exists(), "a resolved source is not written out again");
        let mut unresolved: serde_json::Value = orbital_core::json_value::from_json_str(&std::fs::read_to_string(&resolved_file).unwrap()).unwrap();
        unresolved.as_object_mut().unwrap().remove("resolved");
        let bare = dir.path().join("bare.orb");
        std::fs::write(&bare, unresolved.to_string()).unwrap();
        let unstamped = read(&bare, &out.join("bare.orb"));
        assert_eq!(unstamped["loadedResolved"], false, "control: an .orb without the stamp is authored: {unstamped}");
        assert!(out.join("bare.orb").exists(), "control: an unresolved .orb is resolved and written");
    }

    #[test]
    fn read_with_resolve_names_where_the_program_lives() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE.replacen("app note-pad [", "app note-pad [\n  locales: [en, ar],", 1)).unwrap();
        let read = |file: &std::path::Path, output: Option<&std::path::Path>| {
            let mut options = serde_json::json!({ "resolve": true, "path": file.display().to_string() });
            if let Some(out) = output {
                options["output"] = out.display().to_string().into();
            }
            ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
        };
        let written = dir.path().join("dist");
        std::fs::create_dir(&written).unwrap();
        let app = written.join("app.orb");
        let authored = json(&read(&source, Some(&app)).expect("resolves and writes"));
        assert_eq!(authored["programPath"], app.display().to_string(), "an authored source lives at its output: {authored}");
        assert_eq!(authored["loadedResolved"], false);
        assert!(app.exists());
        assert_eq!(std::fs::read_dir(&written).unwrap().count(), 1, "the program carries its messages: nothing is written beside it");
        assert!(authored["program"]["messages"]["ar"].is_object(), "{authored}");

        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let again = json(&read(&app, Some(&elsewhere.join("app.orb"))).expect("loads as it is"));
        assert_eq!(again["programPath"], app.display().to_string(), "a resolved source lives where it was read: {again}");
        assert_eq!(again["loadedResolved"], true);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing is written when the source is resolved");

        let bare = json(&read(&app, None).expect("a resolved source with locales needs no output"));
        assert_eq!(bare["programPath"], app.display().to_string(), "{bare}");
        assert_eq!(bare["program"], again["program"]);

        let in_memory = json(&read(&source, None).expect("an authored source with locales needs no output"));
        let mut locales: Vec<&String> = in_memory["program"]["messages"].as_object().expect("messages").keys().collect();
        locales.sort();
        assert_eq!(locales, ["ar", "en"], "the program carries each declared locale's messages: {in_memory}");
        assert!(in_memory.get("programPath").is_none(), "{in_memory}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3, "nothing new is written beside the source (note.lolo, dist, elsewhere)");
        assert!(in_memory.get("catalogs").is_none() && bare.get("catalogs").is_none(), "control: no catalogs ride beside the program: {bare}");
    }

    #[test]
    fn read_with_resolve_without_text_and_with_output_answers_no_text() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE.replacen("app note-pad [", "app note-pad [\n  locales: [en, ar],", 1)).unwrap();
        let read = |file: &std::path::Path, output: &std::path::Path| {
            let options = from_json(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string(), "output": output.display().to_string() })).unwrap();
            json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"))
        };
        let dist = dir.path().join("dist");
        std::fs::create_dir(&dist).unwrap();
        let app = dist.join("app.orb");
        let authored = read(&source, &app);
        assert!(authored.get("text").is_none(), "no text in the answer: {authored}");
        assert_eq!(authored["loadedResolved"], false);
        assert_eq!(authored["programPath"], app.display().to_string());
        assert_eq!(authored["program"]["name"], "note-pad");
        assert!(app.exists(), "an authored source is written to output");
        assert_eq!(std::fs::read_dir(&dist).unwrap().count(), 1, "the program carries its messages: nothing is written beside it");

        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let again = read(&app, &elsewhere.join("app.orb"));
        assert!(again.get("text").is_none(), "{again}");
        assert_eq!(again["loadedResolved"], true);
        assert_eq!(again["programPath"], app.display().to_string());
        assert_eq!(again["program"], authored["program"]);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "a resolved source is answered in place");
    }

    #[test]
    fn control_read_with_resolve_without_text_and_output_answers_program_and_lazy_only() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "text": false, "path": source.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        assert_eq!(answer["lazy"], serde_json::json!([]), "{answer}");
        assert!(answer.get("text").is_none() && answer.get("loadedResolved").is_none() && answer.get("programPath").is_none(), "{answer}");
        assert!(answer.get("placements").is_none(), "placements are answered only when asked: {answer}");
    }

    /// G-ORBITAL-CLI-012: a resolve answer is linked, so two uses of one atom reach a reader as two named traits.
    #[test]
    fn g_orbital_cli_012_read_with_resolve_answers_every_trait_of_a_shared_atom_with_its_name() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("upstream.orb"),
            r#"{ "name": "up", "version": "1.0.0", "orbitals": [{ "name": "DocOrbital",
              "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
              "traits": [{ "name": "DocView", "linkedEntity": "Doc",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "OPEN" }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "main", { "type": "typography", "content": "x" }]] }] } }],
              "pages": [{ "name": "DocPage", "path": "/docs", "traits": [{ "ref": "DocView" }] }] }] }"#,
        )
        .unwrap();
        let importer = |name: &str| {
            format!(
                r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}], "entity": "Up.orbitals.DocOrbital.entity",
                  "traits": [], "reference": {{ "ref": "Up.orbitals.DocOrbital" }} }}"#
            )
        };
        let source = dir.path().join("consumer.orb");
        std::fs::write(&source, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{}, {}] }}"#, importer("First"), importer("Second"))).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "text": false, "path": source.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        let names: Vec<_> = answer["program"]["orbitals"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|o| o["traits"].as_array().into_iter().flatten())
            .map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names.len(), 2, "{answer}");
        assert!(names.iter().all(Option::is_some), "every answered trait carries its name: {answer}");
    }

    #[test]
    fn describe_lists_every_trait_of_a_shared_atom() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::Builder::new().prefix(".describe-shared-").tempdir_in(".").expect("tempdir under the describe root");
        std::fs::write(
            dir.path().join("upstream.orb"),
            r#"{ "name": "up", "version": "1.0.0", "orbitals": [{ "name": "DocOrbital",
              "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
              "traits": [{ "name": "DocView", "linkedEntity": "Doc",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "OPEN" }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "main", { "type": "typography", "content": "x" }]] }] } }],
              "pages": [{ "name": "DocPage", "path": "/docs", "traits": [{ "ref": "DocView" }] }] }] }"#,
        )
        .unwrap();
        let importer = |name: &str| {
            format!(
                r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}], "entity": "Up.orbitals.DocOrbital.entity",
                  "traits": [], "reference": {{ "ref": "Up.orbitals.DocOrbital" }} }}"#
            )
        };
        let source = dir.path().join("consumer.orb");
        std::fs::write(&source, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{}, {}] }}"#, importer("First"), importer("Second"))).unwrap();
        let value = from_json(serde_json::json!({ "behavior": source.display().to_string() })).unwrap();
        let described = json(&ProgramHost.run("behavior/describe", &[value]).expect("describes"));
        let listed: usize = described["orbitals"].as_array().into_iter().flatten().map(|o| o["traits"].as_array().map_or(0, Vec::len)).sum();
        assert_eq!(listed, 2, "both uses of the shared atom list their trait: {described}");
    }

    #[test]
    fn read_with_resolve_answers_where_the_kernel_places_a_server_call_elsewhere() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE.replace(r#"(set @entity.text "hello")"#, "(set @entity.text \"hello\")\n        (program/self { mounted: true } { emit: { success: INIT } })")).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "text": false, "placements": true, "path": source.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        fn calls_of<'a>(node: &'a serde_json::Value, head: &str, out: &mut Vec<&'a serde_json::Value>) {
            match node {
                serde_json::Value::Array(items) => {
                    if items.first().and_then(serde_json::Value::as_str) == Some(head) {
                        out.push(node);
                    }
                    items.iter().for_each(|item| calls_of(item, head, out));
                }
                serde_json::Value::Object(map) => map.values().for_each(|item| calls_of(item, head, out)),
                _ => {}
            }
        }
        let mut calls = Vec::new();
        calls_of(&answer["program"], "program/self", &mut calls);
        assert_eq!(calls.len(), 1, "{answer}");
        let key = orbital_core::value_key::structural_key(&from_json(calls[0].clone()).unwrap()).unwrap();
        assert_eq!(answer["placements"], serde_json::json!({ key: "any" }), "a mounted reflection runs where its step runs");
    }

    #[test]
    fn control_read_with_resolve_answers_no_placement_for_a_program_with_only_its_registry_sites() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "text": false, "placements": true, "path": source.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        assert_eq!(answer["placements"], serde_json::json!({}), "{answer}");
    }

    #[test]
    fn control_read_with_resolve_refuses_a_resolved_orb_of_another_type_contract() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let mut resolved: serde_json::Value = orbital_core::json_value::from_json_str(&resolved_read(&source, None).map(|r| r.text).unwrap()).unwrap();
        resolved["resolved"]["typeContractVersion"] = 999.into();
        let stale = dir.path().join("stale.orb");
        std::fs::write(&stale, resolved.to_string()).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "path": stale.display().to_string() })).unwrap();
        let refused = ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).unwrap_err();
        assert!(refused.message.contains("type contract version 999"), "{}", refused.message);
    }

    #[test]
    fn read_with_resolve_in_memory_names_no_program_path() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "resolve": true, "path": source.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"));
        assert!(answer.get("programPath").is_none(), "resolved in memory and written nowhere: {answer}");
    }

    #[test]
    fn read_with_resolve_answers_a_resolved_orb_as_it_is() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let resolved_text = resolved_read(&source, None).map(|r| r.text).expect("orb resolve");
        let resolved_file = dir.path().join("note.orb");
        std::fs::write(&resolved_file, &resolved_text).unwrap();
        let read = |file: &std::path::Path| {
            let options = from_json(serde_json::json!({ "resolve": true, "path": file.display().to_string() })).unwrap();
            json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("resolves"))
        };
        let answer = read(&resolved_file);
        assert!(answer["program"]["resolved"]["orb"].is_string(), "{answer}");
        assert_eq!(answer["program"], read(&source)["program"]);
    }

    #[test]
    fn the_resolved_value_is_the_printed_resolve_read_back() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("note.lolo");
        std::fs::write(&source, NOTE).unwrap();
        let printed: Value = orbital_core::json_value::program_from_json::<Value>(resolved_read(&source, None).map(|r| r.text).expect("orb resolve").as_bytes())
            .expect("reads back");
        let direct = resolved_value(&source, false).expect("resolved value");
        assert_eq!(direct.get_path("program").as_deref(), Some(&printed));
        assert_eq!(direct.get_path("lazy").as_deref(), Some(&Value::array(Vec::<Value>::new())));
        let other = std::fs::write(&source, NOTE.replacen("note-pad", "note-other", 1));
        other.unwrap();
        let changed = resolved_value(&source, false).expect("resolved value");
        assert_ne!(changed.get_path("program").as_deref(), Some(&printed), "control: another program is another value");
    }

    #[test]
    fn read_with_resolve_and_no_text_answers_a_program_with_locales() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE.replacen("app note-pad [", "app note-pad [\n  locales: [en, ar],", 1)).unwrap();
        let read = |extra: serde_json::Value| {
            let mut options = serde_json::json!({ "resolve": true, "path": file.display().to_string() });
            options.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            ProgramHost.run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
        };
        let answer = json(&read(serde_json::json!({ "text": false })).expect("answers the program"));
        assert_eq!(answer["program"]["name"], "note-pad", "{answer}");
        assert!(answer.get("text").is_none(), "no text is printed: {answer}");
        let printed = json(&read(serde_json::json!({})).expect("the printed form needs no output either"));
        assert!(printed["text"].is_string() && printed["program"]["messages"]["en"].is_object(), "{printed}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing is written beside the source");
    }

    /// A program with (`lazy`) or without one `uses lazy` child page, written in `dir`: its path.
    fn program_with_lazy_child(dir: &Path, lazy: bool) -> std::path::PathBuf {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        std::fs::write(dir.join("child.lolo"), "app child [ version: \"1.0.0\" ]\norbital ChildOrbital {\n  entity Note [runtime] {\n    id : string!\n  }\n  trait ChildView -> Note {\n    initial: a\n    state a {\n      INIT -> a\n        (render-ui main { type: \"typography\", content: \"child\" })\n    }\n  }\n  page \"/child\" as ChildPage -> ChildView\n}\n").unwrap();
        let head = if lazy { "uses lazy Child from \"./child\"\n" } else { "" };
        let tail = if lazy { "orbital Kid = Child.orbitals.ChildOrbital {\n}\n" } else { "" };
        let file = dir.join(if lazy { "with.lolo" } else { "without.lolo" });
        std::fs::write(&file, format!("app main [ version: \"1.0.0\" ]\n{head}orbital MainOrbital {{\n  entity Item [runtime] {{\n    id : string!\n  }}\n  trait MainView -> Item {{\n    initial: a\n    state a {{\n      INIT -> a\n        (render-ui main {{ type: \"typography\", content: \"main\" }})\n    }}\n  }}\n  page \"/\" as Home -> MainView\n}}\n{tail}")).unwrap();
        file
    }

    #[test]
    fn a_resolved_behavior_names_its_lazy_source_and_carries_no_lazy_program() {
        let dir = tempfile::tempdir().expect("tempdir");
        let with = resolved_behavior_program(&program_with_lazy_child(dir.path(), true), "pkg/with", false).expect("resolves");
        let with = json(&with);
        assert_eq!(with["lazySource"], serde_json::json!({ "behavior": "pkg/with" }), "{with}");
        assert!(with.get("lazyPrograms").is_none(), "its lazy programs are read one at a time, never carried: {with}");
        assert!(with["lazyPages"][0]["orbRef"].is_string(), "the lazy page still names its file: {with}");
        let without = json(&resolved_behavior_program(&program_with_lazy_child(dir.path(), false), "pkg/without", false).expect("resolves"));
        assert!(without.get("lazySource").is_none(), "control: no lazy import, no lazy source: {without}");
    }

    #[test]
    fn a_resolved_behaviors_lazy_program_is_answered_by_the_file_its_lazy_page_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = program_with_lazy_child(dir.path(), true);
        let with = json(&resolved_behavior_program(&file, "pkg/with", false).expect("resolves"));
        let orb_ref = with["lazyPages"][0]["orbRef"].as_str().expect("the lazy page names its file").to_string();
        let child = json(&resolved_lazy_program(&file, &orb_ref, false).expect("the child resolves"));
        assert!(child["orbitals"].as_array().is_some_and(|o| o.iter().any(|o| o["name"] == "Kid")), "{child}");
        let missing = resolved_lazy_program(&file, "lazy/Nowhere.orb", false).expect_err("an unknown file is refused");
        assert!(missing.to_string().contains("lazy/Nowhere.orb"), "{missing}");
    }

    #[test]
    fn split_pages_option_splits_a_resolved_behaviors_second_page() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site = dir.path().join("site.orb");
        std::fs::write(&site, TWO_PAGE_SITE).expect("write site");
        let split = json(&resolved_behavior_program(&site, "pkg/site", true).expect("resolves"));
        if let Ok(out) = std::env::var("P086_SPLIT_OUT") {
            std::fs::write(out, serde_json::to_string(&split).expect("split json")).expect("write split program");
        }
        assert!(split["lazyPages"].as_array().is_some_and(|pages| !pages.is_empty()), "a second page is a lazy part: {split}");
        assert_eq!(split["lazySource"], serde_json::json!({ "behavior": "pkg/site", "splitPages": true }), "{split}");
        let control = json(&resolved_behavior_program(&site, "pkg/site", false).expect("resolves"));
        assert!(control.get("lazyPages").is_none(), "control: without the option nothing is split: {control}");
    }

    #[test]
    fn a_plain_resolve_keeps_every_page_eager() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site = dir.path().join("site.orb");
        std::fs::write(&site, TWO_PAGE_SITE).expect("write site");
        let plain = json(&resolved_behavior_program(&site, "pkg/site", false).expect("resolves"));
        assert!(plain.get("lazyPages").is_none(), "no flag, no lazy pages: {plain}");
        assert!(plain.get("lazySource").and_then(|s| s.get("splitPages")).is_none(), "no flag, no splitPages key: {plain}");
        assert!(plain["orbitals"].as_array().is_some_and(|o| o.len() == 2), "both pages stay in the program: {plain}");
    }

    #[test]
    #[ignore = "tool: splits the rasm program on demand"]
    fn p_086_split_rasm_program() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").canonicalize().expect("root");
        let source = std::env::var("P086_SOURCE").unwrap_or_else(|_| "app/organisms/std-accounting-rasm.lolo".to_string());
        let path = root.join("packages/almadar-behaviors/behaviors/lolo").join(&source);
        let slug = format!("almadar-behaviors/{}", path.file_stem().and_then(|s| s.to_str()).expect("stem"));
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let old = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&root).expect("cd root");
        let split = std::env::var("P086_WHOLE").is_err();
        let program = resolved_behavior_program(&path, &slug, split).expect("resolves");
        std::env::set_current_dir(old).expect("back");
        std::fs::write(std::env::var("P086_SPLIT_OUT").expect("P086_SPLIT_OUT"), serde_json::to_string(&program).expect("json")).expect("write split program");
    }

    const TWO_PAGE_SITE: &str = r#"{ "name": "site", "version": "1.0.0", "orbitals": [
      { "name": "Home",
        "entity": { "name": "HomeState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
        "traits": [ { "name": "HomeView", "linkedEntity": "HomeState", "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
          "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "Home" }] ] } ] } } ],
        "pages": [ { "name": "HomePage", "path": "/", "traits": [ { "ref": "HomeView" } ] } ] },
      { "name": "About",
        "entity": { "name": "AboutState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
        "traits": [ { "name": "AboutView", "linkedEntity": "AboutState", "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [],
          "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "typography", "content": "About" }] ] } ] } } ],
        "pages": [ { "name": "AboutPage", "path": "/about", "traits": [ { "ref": "AboutView" } ] } ] }
    ] }"#;

    const AWAITING: &str = r#"{ "name": "awaiting", "version": "1.0.0", "orbitals": [ { "name": "Shelf",
      "entity": { "name": "Item", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "name": "Browse", "linkedEntity": "Item",
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true }, { "name": "loading" }, { "name": "ready" } ], "events": [ { "key": "INIT" }, { "key": "LOADED" } ],
          "transitions": [ { "from": "idle", "to": "loading", "event": "INIT", "effects": [ ["fetch", "Item", { "emit": { "success": "LOADED" } }] ] },
            { "from": "loading", "to": "ready", "event": "LOADED", "effects": [ ["render-ui", "main", { "type": "data-grid", "skeleton": "grid" }] ] } ] } } ], "pages": [] } ] }"#;

    #[test]
    fn the_typed_resolved_program_is_the_resolved_value_read_as_a_schema() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("awaiting.orb");
        std::fs::write(&source, AWAITING).unwrap();
        let (typed, lazy) = ProgramHost.resolved_program(&source.display().to_string()).expect("typed read");
        let value = resolved_value(&source, false).expect("resolved value");
        let through: orbital_core::OrbitalSchema = serde_json::from_value(json(&value.get_path("program").expect("program"))).expect("a schema");
        let typed_json = serde_json::to_value(&typed).unwrap();
        assert_eq!(typed_json, serde_json::to_value(&through).unwrap());
        assert!(lazy.is_empty());
        let resolved_file = dir.path().join("awaiting-resolved.orb");
        std::fs::write(&resolved_file, resolved_read(&source, None).map(|r| r.text).expect("orb resolve")).unwrap();
        let (as_it_is, _) = ProgramHost.resolved_program(&resolved_file.display().to_string()).expect("typed read of the resolved file");
        assert!(as_it_is.resolved.is_some());
        assert_eq!(serde_json::to_value(&as_it_is).unwrap()["orbitals"], typed_json["orbitals"], "a resolved file is opened as it is");
        let old_route = resolved_value(&resolved_file, false).expect("resolved value of the resolved file");
        let old_schema: orbital_core::OrbitalSchema = serde_json::from_value(json(&old_route.get_path("program").expect("program"))).expect("a schema");
        assert_eq!(format!("{as_it_is:#?}"), format!("{old_schema:#?}"), "the typed read of a resolved file is the schema the value route built, field for field and in order");
        let refused = ProgramHost.resolved_program("awaiting.orb").expect_err("control: a relative path is refused");
        assert!(refused.message.contains("absolute"), "{}", refused.message);
    }

    #[test]
    fn the_typed_resolved_program_carries_each_lazy_child_under_the_file_its_lazy_page_names() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("child.lolo"), "app child [ version: \"1.0.0\" ]\norbital ChildOrbital {\n  entity Note [runtime] {\n    id : string!\n  }\n  trait ChildView -> Note {\n    initial: a\n    state a {\n      INIT -> a\n        (render-ui main { type: \"typography\", content: \"child\" })\n    }\n  }\n  page \"/child\" as ChildPage -> ChildView\n}\n").unwrap();
        let main = |lazy: bool| {
            let head = if lazy { "uses lazy Child from \"./child\"\n" } else { "" };
            let tail = if lazy { "orbital Kid = Child.orbitals.ChildOrbital {\n}\n" } else { "" };
            format!("app main [ version: \"1.0.0\" ]\n{head}orbital MainOrbital {{\n  entity Item [runtime] {{\n    id : string!\n  }}\n  trait MainView -> Item {{\n    initial: a\n    state a {{\n      INIT -> a\n        (render-ui main {{ type: \"typography\", content: \"main\" }})\n    }}\n  }}\n  page \"/\" as Home -> MainView\n}}\n{tail}")
        };
        let read = |text: String| {
            let file = dir.path().join("main.lolo");
            std::fs::write(&file, text).unwrap();
            ProgramHost.resolved_program(&file.display().to_string()).expect("typed read")
        };
        let (program, lazy) = read(main(true));
        let pages = serde_json::to_value(&program).unwrap()["lazyPages"].clone();
        let file = pages[0]["orbRef"].as_str().expect("the lazy page names its file").to_string();
        assert_eq!(lazy.keys().collect::<Vec<_>>(), vec![&file], "{pages}");
        assert!(lazy[&file].orbitals.iter().any(|o| o.name == "Kid"), "the child program is carried");
        assert!(read(main(false)).1.is_empty(), "control: no lazy import, no children");
    }


    #[test]
    fn read_with_resolve_and_no_text_answers_each_lazy_child_by_its_orbital() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("child.lolo"), "app child [ version: \"1.0.0\" ]\norbital ChildOrbital {\n  entity Note [runtime] {\n    id : string!\n  }\n  trait ChildView -> Note {\n    initial: a\n    state a {\n      INIT -> a\n        (render-ui main { type: \"typography\", content: \"child\" })\n    }\n  }\n  page \"/child\" as ChildPage -> ChildView\n}\n").unwrap();
        let main = |lazy: bool| {
            let head = if lazy { "uses lazy Child from \"./child\"\n" } else { "" };
            let tail = if lazy { "orbital Kid = Child.orbitals.ChildOrbital {\n}\n" } else { "" };
            format!("app main [ version: \"1.0.0\" ]\n{head}orbital MainOrbital {{\n  entity Item [runtime] {{\n    id : string!\n  }}\n  trait MainView -> Item {{\n    initial: a\n    state a {{\n      INIT -> a\n        (render-ui main {{ type: \"typography\", content: \"main\" }})\n    }}\n  }}\n  page \"/\" as Home -> MainView\n}}\n{tail}")
        };
        let read = |text: String| {
            let file = dir.path().join("main.lolo");
            std::fs::write(&file, text).unwrap();
            let options = from_json(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() })).unwrap();
            json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"))
        };
        let with = read(main(true));
        let lazy = with["lazy"].as_array().expect("lazy list");
        assert_eq!(lazy.len(), 1, "{with}");
        assert_eq!(lazy[0]["orbital"], "Kid");
        assert!(lazy[0]["program"]["orbitals"].is_array(), "the child program is answered: {}", lazy[0]);
        assert_eq!(read(main(false))["lazy"], serde_json::json!([]), "control: no lazy import, no children");
    }

    const REFERENCED_ATOM: &str = r#"{ "name": "atom", "version": "1.0.0", "orbitals": [ { "name": "AtomOrbital",
      "entity": { "name": "Widget", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "n", "type": "number" } ] },
      "traits": [ { "name": "Widget", "linkedEntity": "Widget", 
        "config": { "k": { "type": "number", "default": 0 } },
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
          "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["set", "@entity.n", "@config.k"] ] } ] } } ] } ] }"#;

    const REFERENCED_CONSUMER: &str = r#"{ "name": "consumer", "version": "1.0.0", "orbitals": [ { "name": "Composer",
      "uses": [ { "from": "./atom.orb", "as": "Up" } ],
      "entity": { "name": "Rec", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "ref": "Up.traits.Widget", "name": "T", "linkedEntity": "Rec", "config": { "k": { "type": "number", "default": 1 } } } ] } ] }"#;

    #[test]
    fn read_with_references_answers_the_unresolved_program_and_each_reference_with_its_declaration() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM).unwrap();
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, REFERENCED_CONSUMER).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        assert_eq!(answer["program"]["name"], "consumer", "{answer}");
        assert_eq!(answer["program"]["orbitals"][0]["traits"][0]["ref"], "Up.traits.Widget", "the program is unresolved: {answer}");
        let references = answer["references"].as_array().expect("a list");
        assert_eq!(references.len(), 2, "{answer}");
        let uses = references.iter().find(|r| r["kind"] == "uses").expect("the uses import is a reference");
        assert_eq!(uses["alias"], "Up");
        assert_eq!(uses["declaration"], serde_json::json!({}), "an import declaring no app-level config answers an empty one: {uses}");
        assert!(uses.get("aliasOrbitals").is_none(), "{uses}");
        let pair = references.iter().find(|r| r["kind"] == "trait").expect("the trait reference");
        assert_eq!(pair["alias"], "Up");
        assert_eq!(pair["name"], "Widget");
        assert_eq!(pair["path"], "orbitals[name=Composer].traits[0]");
        assert_eq!(pair["callSite"]["config"]["k"]["default"], 1);
        assert_eq!(pair["declaration"], serde_json::json!({ "file": "atom.orb", "orbital": 0, "trait": 0 }), "{pair}");
        let declared = &answer["files"]["atom.orb"]["orbitals"][0]["traits"][0];
        assert_eq!(declared["name"], "Widget", "{answer}");
        assert!(declared.to_string().contains("@config.k"), "{declared}");
    }

    #[test]
    fn read_with_references_answers_one_import_once_for_two_references_to_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM).unwrap();
        let consumer = r#"{ "name": "consumer", "version": "1.0.0", "orbitals": [ { "name": "Composer",
          "uses": [ { "from": "./atom.orb", "as": "Up" } ],
          "entity": { "name": "Rec", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
          "traits": [ { "ref": "Up.traits.Widget", "name": "A", "linkedEntity": "Rec" }, { "ref": "Up.traits.Widget", "name": "B", "linkedEntity": "Rec", "config": { "k": { "type": "number", "default": 2 } } } ] } ] }"#;
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, consumer).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let references = answer["references"].as_array().expect("a list");
        assert_eq!(references.len(), 3, "{answer}");
        let files = answer["files"].as_object().expect("a map");
        assert_eq!(files.keys().collect::<Vec<_>>(), ["atom.orb"], "one entry for the one import: {answer}");
        assert_eq!(files["atom.orb"]["orbitals"].as_array().expect("orbitals").len(), 1);
        assert_eq!(answer["files"].to_string().matches("\"stateMachine\"").count(), 1, "the declaration is serialized once: {answer}");
        let traits: Vec<_> = references.iter().filter(|r| r["kind"] == "trait").collect();
        assert_eq!(traits.len(), 2);
        assert_eq!(traits[0]["declaration"], traits[1]["declaration"], "both name the same declaration");
        assert!(references.iter().all(|r| r.get("aliasOrbitals").is_none()), "{answer}");
    }

    const REFERENCED_SPEC: &str = r#"{ "name": "records", "version": "1.0.0", "orbitals": [ { "name": "Records", "spec": true,
      "expects": [ { "kind": "entity", "name": "Widget", "strict": true, "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "shared", "type": "string" } ] } ],
      "entity": { "name": "Records", "fields": [] }, "traits": [] } ] }"#;

    #[test]
    fn read_with_references_answers_each_bound_spec_with_its_obligations() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("records.orb"), REFERENCED_SPEC).unwrap();
        let consumer = r#"{ "name": "consumer", "version": "1.0.0", "orbitals": [ { "name": "Owner",
          "uses": [ { "from": "./records.orb", "as": "Records" } ],
          "entity": { "name": "Widget", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "shared", "type": "string" } ] },
          "traits": [] } ] }"#;
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, consumer).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let references = answer["references"].as_array().expect("a list");
        let spec = references.iter().find(|r| r["kind"] == "spec").expect("the bound spec is a reference");
        assert_eq!(spec["alias"], "Records", "{spec}");
        assert_eq!(spec["name"], "Records", "{spec}");
        assert_eq!(spec["path"], "orbitals[0]", "the same path the uses row of this orbital names: {spec}");
        assert_eq!(spec["declaration"], serde_json::json!({ "file": "records.orb", "index": 0 }), "{spec}");
        let declared = &answer["files"]["records.orb"]["orbitals"][0];
        assert_eq!(declared["expects"][0]["name"], "Widget", "{answer}");
        assert_eq!(declared["expects"][0]["shape"][1]["name"], "shared", "{answer}");
    }

    #[test]
    fn control_read_with_references_answers_no_spec_for_an_import_that_is_not_a_spec() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM).unwrap();
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, REFERENCED_CONSUMER).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let references = answer["references"].as_array().expect("a list");
        assert!(references.iter().all(|r| r["kind"] != "spec"), "{answer}");
    }

    #[test]
    fn read_with_references_answers_no_files_for_a_program_with_no_uses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("atom.orb");
        std::fs::write(&file, REFERENCED_ATOM).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        assert_eq!(answer["files"], serde_json::json!({}), "{answer}");
        assert_eq!(answer["references"], serde_json::json!([]), "{answer}");
    }

    #[test]
    fn read_with_references_pairs_an_orbital_reference_with_the_other_orbitals_of_its_import() {
        let upstream = r#"{ "name": "up", "version": "1.0.0", "config": { "title": { "type": "string", "default": "t" } }, "orbitals": [
          { "name": "MainOrbital", "entity": { "name": "Widget", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [ { "name": "id", "type": "string", "required": true } ] }, "traits": [] },
          { "name": "OtherOrbital", "entity": { "name": "Other", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [ { "name": "id", "type": "string", "required": true } ] }, "traits": [] } ] }"#;
        let consumer = r#"{ "name": "consumer", "version": "1.0.0", "orbitals": [ { "name": "Local",
          "uses": [ { "from": "./up.orb", "as": "Up", "config": { "title": { "type": "string", "default": "x" } } } ],
          "entity": "Up.orbitals.MainOrbital.entity", "traits": [], "reference": { "ref": "Up.orbitals.MainOrbital" } } ] }"#;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("up.orb"), upstream).unwrap();
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, consumer).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let references = answer["references"].as_array().expect("a list");
        let orbital = references.iter().find(|r| r["kind"] == "orbital").expect("the orbital reference");
        assert_eq!(orbital["declaration"], serde_json::json!({ "file": "up.orb", "index": 0 }), "{orbital}");
        assert!(orbital.get("aliasOrbitals").is_none(), "{orbital}");
        let declared = answer["files"]["up.orb"]["orbitals"].as_array().expect("the orbitals of the import");
        assert_eq!(declared[0]["name"], "MainOrbital", "{answer}");
        assert_eq!(declared.len(), 2, "{answer}");
        assert_eq!(declared[1]["name"], "OtherOrbital");
        assert_eq!(declared[1]["entity"]["name"], "Other");
        let uses = references.iter().find(|r| r["kind"] == "uses").expect("the uses import");
        assert_eq!(uses["callSite"]["config"]["title"]["default"], "x", "{uses}");
        assert!(uses["declaration"]["title"].is_object(), "the import's declared app-level knob: {uses}");
    }

    fn prover_program(guard: Option<serde_json::Value>, invariant: serde_json::Value) -> serde_json::Value {
        let mut transition = serde_json::json!({ "from": "open", "to": "open", "event": "ADD",
            "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] });
        if let Some(g) = guard {
            transition["guard"] = g;
        }
        serde_json::json!({ "name": "App", "version": "1.0.0", "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Order", "collection": "orders", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "total", "type": "number", "required": true },
                { "name": "status", "type": "string" } ] },
            "expects": [{ "kind": "entity", "name": "Order", "invariants": [invariant], "strict": true }],
            "traits": [{ "name": "Checkout", "linkedEntity": "Order", "stateMachine": {
                "states": [{ "name": "open", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "Init" }, { "key": "ADD", "name": "Add", "payloadSchema": [{ "name": "total", "type": "number", "required": true }] }],
                "transitions": [transition] } }],
            "pages": [] }] })
    }

    fn prove_program(program: serde_json::Value, options: Option<serde_json::Value>) -> Result<serde_json::Value, SubstrateFailure> {
        let mut args = vec![from_json(program).unwrap()];
        args.extend(options.map(|o| from_json(o).unwrap()));
        ProgramHost.run("program/prove", &args).map(|v| json(&v))
    }

    #[test]
    fn prove_answers_a_confirmed_counterexample_as_violated() {
        let answer = prove_program(prover_program(None, serde_json::json!([">=", "@entity.total", 0])), None).expect("answers");
        let findings = answer["findings"].as_array().expect("a list");
        assert_eq!(findings.len(), 1, "{answer}");
        assert_eq!(findings[0]["verdict"], "violated");
        assert!(findings[0]["counterexample"]["payload"]["total"].as_f64().unwrap() < 0.0, "{answer}");
        assert_eq!(findings[0]["proposition"]["kind"], "row");
        assert_eq!(findings[0]["proposition"]["entity"], "Order");
        assert_eq!(findings[0]["proposition"]["expr"], serde_json::json!([">=", "@entity.total", 0]));
        assert!(findings[0]["site"].as_str().unwrap().contains("Checkout"), "{answer}");
        let reason = findings[0]["reason"].as_str().unwrap();
        assert!(reason.contains("(>= @entity.total 0)") && reason.contains("false on the counterexample"), "the violation names what failed: {reason}");
        let unproved = prove_program(prover_program(Some(serde_json::json!([">=", "@payload.total", 0])), serde_json::json!([">", ["str/len", "@entity.status"], 0])), None).expect("answers");
        assert_ne!(unproved["findings"][0]["reason"], findings[0]["reason"], "control: an unproved finding keeps the prover's own reason");
    }

    #[test]
    fn serialized_builds_the_same_value_in_the_same_key_order_as_the_json_round_trip() {
        let program = prover_program(None, serde_json::json!([">=", "@entity.total", 0]));
        let schema: orbital_core::OrbitalSchema = orbital_core::json_value::from_json_value(&program).expect("a program");
        let report = orbital_core::proof::prove_report(&schema);
        let direct = serialized(&report).expect("serializes");
        let round_trip = from_json(serde_json::to_value(&report).unwrap()).unwrap();
        assert_eq!(serde_json::to_string(&json(&direct)).unwrap(), serde_json::to_string(&json(&round_trip)).unwrap());
    }

    #[test]
    fn prove_answers_an_undecidable_atom_as_unproved_with_its_reason() {
        let program = prover_program(Some(serde_json::json!([">=", "@payload.total", 0])), serde_json::json!([">", ["str/len", "@entity.status"], 0]));
        let answer = prove_program(program, None).expect("answers");
        let findings = answer["findings"].as_array().expect("a list");
        assert_eq!(findings.len(), 1, "{answer}");
        assert_eq!(findings[0]["verdict"], "unproved");
        assert!(findings[0]["reason"].as_str().unwrap().contains("str/len"), "{answer}");
    }

    #[test]
    fn control_prove_answers_no_finding_for_a_proved_proposition_and_for_a_program_with_none() {
        let proved = prover_program(Some(serde_json::json!([">=", "@payload.total", 0])), serde_json::json!([">=", "@entity.total", 0]));
        assert_eq!(prove_program(proved, None).expect("answers"), serde_json::json!({ "findings": [] }));
        let mut none = prover_program(None, serde_json::json!(true));
        none["orbitals"][0]["expects"] = serde_json::json!([]);
        assert_eq!(prove_program(none, None).expect("answers"), serde_json::json!({ "findings": [] }));
    }

    #[test]
    fn prove_reads_the_file_at_an_absolute_path_and_refuses_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("shop.orb");
        std::fs::write(&file, prover_program(None, serde_json::json!([">=", "@entity.total", 0])).to_string()).unwrap();
        let by_path = |path: &str| {
            let options = from_json(serde_json::json!({ "path": path })).unwrap();
            ProgramHost.run("program/prove", &[Value::Null, options]).map(|v| json(&v))
        };
        let answer = by_path(&file.display().to_string()).expect("answers");
        assert_eq!(answer["findings"][0]["verdict"], "violated", "{answer}");
        assert!(by_path("shop.orb").unwrap_err().message.contains("absolute `path`"));
        assert!(by_path("/nowhere/shop.orb").unwrap_err().message.contains("Failed to read"));
        let unknown = from_json(serde_json::json!({ "path": file.display().to_string(), "bogus": true })).unwrap();
        assert!(ProgramHost.run("program/prove", &[Value::Null, unknown]).unwrap_err().message.contains("unsupported option"));
        assert!(prove_program(serde_json::json!({ "name": "x" }), None).unwrap_err().message.contains("not a program"));
    }

    fn os_grants_program(grants: serde_json::Value, call: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "name": "App", "version": "1.0.0", "orbitals": [{
            "name": "Files", "osGrants": grants,
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [{ "name": "Reader", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "Init" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [call] }] } }],
            "pages": [] }] })
    }

    fn os_grants_of(program: serde_json::Value, options: Option<serde_json::Value>) -> Result<serde_json::Value, SubstrateFailure> {
        let mut args = vec![from_json(program).unwrap()];
        args.extend(options.map(|o| from_json(o).unwrap()));
        ProgramHost.run("program/os-grants", &args).map(|v| json(&v))
    }

    #[test]
    fn os_grants_answers_a_missing_grant_and_control_a_covered_call_has_no_finding() {
        let grants = serde_json::json!({ "fs": [{ "glob": "/data/**", "modes": ["read"] }] });
        let answer = os_grants_of(os_grants_program(grants.clone(), serde_json::json!(["os/read-file", "/etc/passwd"])), None).expect("answers");
        let findings = answer["findings"].as_array().expect("a list");
        assert_eq!(findings.len(), 1, "the written pass reports missing only; unused is the final pass's: {answer}");
        assert_eq!(findings[0]["code"], "missing");
        assert_eq!(findings[0]["orbital"], "Files");
        assert_eq!(findings[0]["call"], "os/read-file");
        assert_eq!(findings[0]["grant"], "fs: { \"/etc/passwd\": [read] }");
        let finished = os_grants_of(os_grants_program(grants.clone(), serde_json::json!(["os/read-file", "/etc/passwd"])), Some(serde_json::json!({ "final": true }))).expect("answers");
        assert!(finished["findings"].as_array().expect("a list").iter().any(|f| f["code"] == "unused"), "the final pass reports the unused grant: {finished}");
        let covered = os_grants_of(os_grants_program(grants, serde_json::json!(["os/read-file", "/data/a"])), None).expect("answers");
        assert_eq!(covered, serde_json::json!({ "findings": [] }));
    }

    #[test]
    fn os_grants_answers_a_computed_target_and_the_final_pass_reads_config() {
        let computed = os_grants_of(os_grants_program(serde_json::json!({}), serde_json::json!(["os/read-file", "@payload.path"])), None).expect("answers");
        assert_eq!(computed["findings"][0]["code"], "target-not-static");
        assert_eq!(computed["findings"][0]["argument"], 1);
        let mut fed = os_grants_program(serde_json::json!({ "exec": ["ls"] }), serde_json::json!(["os/spawn", "@config.cmd", []]));
        fed["orbitals"][0]["traits"][0]["config"] = serde_json::json!({ "cmd": { "type": "string", "default": "git" } });
        let written = os_grants_of(fed.clone(), None).expect("answers");
        assert_eq!(written, serde_json::json!({ "findings": [] }), "control: the written pass defers a config target and reports no unused: {written}");
        let finished = os_grants_of(fed, Some(serde_json::json!({ "final": true }))).expect("answers");
        assert_eq!(finished["findings"][0]["code"], "missing");
        assert_eq!(finished["findings"][0]["via"], "config");
    }

    #[test]
    fn os_grants_reads_the_file_at_an_absolute_path_and_refuses_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("files.orb");
        std::fs::write(&file, os_grants_program(serde_json::json!({}), serde_json::json!(["os/memory-info"])).to_string()).unwrap();
        let by_path = |options: serde_json::Value| ProgramHost.run("program/os-grants", &[Value::Null, from_json(options).unwrap()]).map(|v| json(&v));
        let answer = by_path(serde_json::json!({ "path": file.display().to_string() })).expect("answers");
        assert_eq!(answer["findings"][0]["code"], "missing", "{answer}");
        assert!(by_path(serde_json::json!({ "path": "files.orb" })).unwrap_err().message.contains("absolute `path`"));
        assert!(by_path(serde_json::json!({ "path": file.display().to_string(), "bogus": true })).unwrap_err().message.contains("unsupported option"));
        assert!(os_grants_of(serde_json::json!({ "name": "x" }), None).unwrap_err().message.contains("not a program"));
    }

    const DEAD_GUARD_GRANT: &str = "app dead-guard [\n  version: \"1.0.0\",\n  env: [\"DG_FIRST\", \"DG_SECOND\", \"DG_THIRD\"]\n]\n\norbital DeadGuardOrbital {\n  entity DeadGuardRow [runtime] {\n    id : string!\n    seen : string = \"\"\n  }\n\n  trait DeadGuard -> DeadGuardRow [server] {\n    initial: idle\n\n    state idle {\n      INIT -> idle when @config.fromEnv\n        (os/getenv \"DG_FIRST\" { emit: { success: DG_GOT, failure: DG_FAILED } })\n      INIT -> idle when (not @config.fromEnv)\n      DG_GOT -> idle\n        (os/getenv \"DG_SECOND\" { emit: { success: DG_DONE, failure: DG_FAILED } })\n      DG_DONE -> idle\n        (set @entity.seen \"done\")\n      DG_FAILED -> idle\n    }\n\n    emits {\n      DG_GOT { value : { value : string }! }\n      DG_DONE { value : { value : string }! }\n      DG_FAILED { error : string }\n    }\n\n    listens {\n      DG_GOT { value : { value : string }! }\n      DG_DONE { value : { value : string }! }\n      DG_FAILED { error : string }\n    }\n\n    config {\n      fromEnv : boolean = false\n    }\n  }\n}\n";

    // G-CROSS-1131, G-CROSS-1128: the program a first resolve holds in memory and the same program read back from its stored form answer the
    // static grant check alike: a grant no call uses is unused on both, one used behind a knob-gated guard is used on both.
    #[test]
    fn os_grants_cold_and_stored_program_agree() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("dead-guard.lolo");
        std::fs::write(&file, DEAD_GUARD_GRANT).unwrap();
        let cold = super::super::dev::resolved_file(&file).expect("resolves");
        let mut linked_cold = cold.schema().clone();
        orbital_core_eval::link::link(&mut linked_cold).expect("links");
        let guards: Vec<String> = linked_cold.orbitals.iter().flat_map(|o| o.traits.iter()).filter_map(|t| match t {
            orbital_core::schema::TraitReference::Inline(td) => Some(td),
            _ => None,
        }).flat_map(|td| td.state_machine.transitions.iter().map(|tr| format!("{} guard {:?} dead {}", tr.event, tr.guard, tr.guard.as_ref().is_some_and(|g| g.is_statically_false())))).collect();
        let stored: orbital_core::OrbitalSchema = orbital_core::json_value::from_json_value(&serde_json::to_value(cold.schema()).expect("serializes")).expect("reads back");
        let unused = |schema: &orbital_core::OrbitalSchema| -> Vec<String> {
            orbital_core_eval::os_grants::os_grant_findings(schema, orbital_core::runtime::os_grants::OsGrantPass::Final)
                .expect("checks").iter().filter(|f| f.code == orbital_core::runtime::os_grants::OsGrantFindingCode::Unused).map(|f| f.site.clone()).collect()
        };
        let (held, read_back) = (unused(cold.schema()), unused(&stored));
        assert_eq!(held, read_back, "the in-memory program and its stored form disagree; transitions: {guards:?}");
        assert_eq!(held, vec!["osGrants.env[2]".to_string()], "DG_FIRST is used behind a guard reading a knob (stamped before the fold), DG_THIRD by no call; transitions: {guards:?}");
        let gated = |schema: &orbital_core::OrbitalSchema| schema.orbitals[0].os_grants.as_ref().map(|g| g.config_gated.clone()).unwrap_or_default();
        assert!(!gated(cold.schema()).is_empty(), "the inline phase stamps what the knob-gated call needs on the orbital's grants");
        assert_eq!(gated(cold.schema()), gated(&stored), "the stamp survives the stored form");
        assert!(gated(cold.schema()).iter().all(|g| !g.knobs.is_empty()), "every stamp names the knob it sits behind");
    }

    const GATED_ATOM: &str = r#"{ "name": "gated-atom", "version": "1.0.0", "osGrants": { "env": ["COMPOSED_VAR", "NEVER_CALLED"] }, "orbitals": [ { "name": "AtomOrbital",
      "entity": { "name": "Widget", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "name": "Gated", "linkedEntity": "Widget",
        "config": { "on": { "type": "boolean", "default": true } },
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
          "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "guard": "@config.on", "effects": [ ["os/getenv", "COMPOSED_VAR", { "emit": { "success": "LOAD", "failure": "LOAD" } }] ] } ] } } ] } ] }"#;

    const GATED_CONSUMER: &str = r#"{ "name": "gated-consumer", "version": "1.0.0", "orbitals": [ { "name": "Composer",
      "uses": [ { "from": "./gated-atom.orb", "as": "Up" } ],
      "entity": { "name": "Rec", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "ref": "Up.traits.Gated", "name": "T", "linkedEntity": "Rec", "config": { "on": { "type": "boolean", "default": false } } } ] } ] }"#;

    // G-CROSS-1128: a composed atom's call behind a guard reading a knob the composer sets false keeps its stamped grant, on
    // the held program and on its stored form; the grant no call uses is still dropped from the composed orbital.
    #[test]
    fn composed_knob_gated_call_keeps_its_grant_and_the_stamp_survives_storing() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("gated-atom.orb"), GATED_ATOM).unwrap();
        let file = dir.path().join("gated-consumer.orb");
        std::fs::write(&file, GATED_CONSUMER).unwrap();
        let cold = super::super::dev::resolved_file(&file).expect("resolves");
        let stored: orbital_core::OrbitalSchema = orbital_core::json_value::from_json_value(&serde_json::to_value(cold.schema()).expect("serializes")).expect("reads back");
        let held = |schema: &orbital_core::OrbitalSchema| schema.orbitals[0].os_grants.clone().unwrap_or_default();
        assert_eq!(held(cold.schema()).env, vec!["COMPOSED_VAR".to_string()], "the grant behind the gated call stays, the one no call uses is pruned");
        assert_eq!(held(&stored), held(cold.schema()), "the stored form carries the same grants and stamp");
        let unused = |schema: &orbital_core::OrbitalSchema| -> Vec<String> {
            orbital_core_eval::os_grants::os_grant_findings(schema, orbital_core::runtime::os_grants::OsGrantPass::Final)
                .expect("checks").iter().filter(|f| f.code == orbital_core::runtime::os_grants::OsGrantFindingCode::Unused).map(|f| f.site.clone()).collect()
        };
        assert!(unused(cold.schema()).is_empty() && unused(&stored).is_empty(), "the gated call's grant is used on both");
    }

    // G-CROSS-1131: the calls std-orb-lint-input and std-orb-lint-os-grants make, in their order (the lowered text, the
    // references read, then the written pass and the final pass), answer the same twice, and the grant used only under a
    // statically false guard is unused in the final pass on each.
    #[test]
    fn os_grants_cold_chain_matches_warm() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("dead-guard.lolo");
        std::fs::write(&file, DEAD_GUARD_GRANT).unwrap();
        let path = file.display().to_string();
        let run = |op: &str, first: Value, options: serde_json::Value| ProgramHost.run(op, &[first, from_json(options).unwrap()]).map(|v| json(&v));
        let chain = || -> (Vec<String>, Vec<String>) {
            run("program/read", Value::String(DEAD_GUARD_GRANT.to_string().into()), serde_json::Value::Null).ok();
            run("program/read", Value::String(String::new().into()), serde_json::json!({ "references": true, "path": path })).expect("references");
            let sites = |answer: serde_json::Value, code: &str| -> Vec<String> {
                answer["findings"].as_array().expect("a list").iter().filter(|f| f["code"] == code).map(|f| f["site"].as_str().expect("a site").to_string()).collect()
            };
            let written = run("program/os-grants", Value::Null, serde_json::json!({ "path": path, "final": false })).expect("written pass");
            let finished = run("program/os-grants", Value::Null, serde_json::json!({ "path": path, "final": true })).expect("final pass");
            (sites(written, "unused"), sites(finished, "unused"))
        };
        let cold = chain();
        let warm = chain();
        assert_eq!(cold, warm, "the same calls answered differently the second time");
        assert_eq!(cold.1, vec!["osGrants.env[2]".to_string()], "the final pass reports DG_THIRD, which no call uses, and not DG_FIRST, used behind a knob-gated guard: {cold:?}");
        assert!(cold.0.is_empty(), "the written pass reports no unused entry: {cold:?}");
    }

    // G-ORB-704: the grant check reads the program whole, so a grant only a `uses lazy` orbital's call uses is used.
    #[test]
    fn os_grants_count_a_lazy_orbitals_calls_as_the_programs() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let child = "app child [ version: \"1.0.0\" ]\norbital KidOrbital {\n  entity KidRow [runtime] {\n    id : string!\n  }\n  trait KidRead -> KidRow [server] {\n    initial: idle\n    state idle {\n      INIT -> idle\n        (os/getenv \"LAZY_VAR\" { emit: { success: GOT, failure: FAILED } })\n      GOT -> idle\n      FAILED -> idle\n    }\n    emits {\n      GOT { value : { value : string }! }\n      FAILED { error : string }\n    }\n    listens {\n      GOT { value : { value : string }! }\n      FAILED { error : string }\n    }\n  }\n  page \"/kid\" as KidPage -> KidRead\n}\n";
        let parent = "app main [ version: \"1.0.0\", env: [\"LAZY_VAR\"] ]\nuses lazy Child from \"./child\"\norbital MainOrbital {\n  entity Item [runtime] {\n    id : string!\n  }\n  trait MainView -> Item {\n    initial: a\n    state a {\n      INIT -> a\n        (render-ui main { type: typography, content: \"main\" })\n    }\n  }\n  page \"/\" as Home -> MainView\n}\norbital Kid = Child.orbitals.KidOrbital {\n}\n";
        std::fs::write(dir.path().join("child.lolo"), child).unwrap();
        let file = dir.path().join("main.lolo");
        std::fs::write(&file, parent).unwrap();
        let options = from_json(serde_json::json!({ "path": file.display().to_string(), "final": true })).unwrap();
        let answer = json(&ProgramHost.run("program/os-grants", &[Value::Null, options]).expect("answers"));
        let unused: Vec<&serde_json::Value> = answer["findings"].as_array().expect("a list").iter().filter(|f| f["code"] == "unused").collect();
        assert!(unused.is_empty(), "the lazy orbital's call uses LAZY_VAR: {answer}");
    }

    #[test]
    fn control_read_with_references_answers_none_for_a_program_without_uses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("atom.orb");
        std::fs::write(&file, REFERENCED_ATOM).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        assert_eq!(answer["references"], serde_json::json!([]));
    }

    #[test]
    fn read_with_references_after_a_resolve_answers_from_that_resolution() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM).unwrap();
        let file = dir.path().join("consumer.orb");
        std::fs::write(&file, REFERENCED_CONSUMER).unwrap();
        let resolve = from_json(serde_json::json!({ "resolve": true, "text": false, "path": file.display().to_string() })).unwrap();
        ProgramHost.run("program/read", &[Value::String(String::new().into()), resolve]).expect("resolves");
        let held = super::super::dev::resolved_file(&file).expect("held");
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let serving = orbital_core::runtime::memory_release::serving();
        assert_eq!(held.references().is_some(), !serving, "a server holds no references; any other process holds them with the resolution");
        assert_eq!(std::sync::Arc::ptr_eq(&held, &super::super::dev::resolved_file(&file).expect("held")), !serving, "no second resolution unless serving");
        assert_eq!(answer["references"].as_array().expect("a list").len(), 2, "{answer}");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM.replace("Widget", "Gadget")).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let changed = ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).map(|v| json(&v));
        assert!(changed.is_err(), "control: an import that changed is resolved again, and its trait is gone: {changed:?}");
    }

    #[test]
    fn read_with_references_answers_none_of_the_references_a_lazy_behavior_resolves() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("atom.orb"), REFERENCED_ATOM).unwrap();
        std::fs::write(dir.path().join("page.orb"), REFERENCED_CONSUMER.replace("\"consumer\"", "\"page\"")).unwrap();
        let site = r#"{ "name": "site", "version": "1.0.0", "orbitals": [ { "name": "Home",
          "uses": [ { "from": "./page.orb", "as": "Late", "lazy": true } ],
          "entity": { "name": "HomeState", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
          "traits": [], "pages": [] } ] }"#;
        let file = dir.path().join("site.orb");
        std::fs::write(&file, site).unwrap();
        let options = from_json(serde_json::json!({ "references": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("answers"));
        let references = answer["references"].as_array().expect("a list");
        assert!(references.iter().all(|r| r["alias"] != "Up"), "the lazy page's own reference is not the site's: {answer}");
    }

    #[test]
    fn control_read_with_references_refuses_a_relative_path_an_unknown_option_and_a_second_mode() {
        let read = |options: serde_json::Value| {
            ProgramHost
                .run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
                .unwrap_err()
                .message
        };
        assert!(read(serde_json::json!({ "references": true, "path": "note.orb" })).contains("absolute `path`"));
        assert!(read(serde_json::json!({ "references": true, "path": "/x/note.orb", "bogus": true })).contains("unsupported option \"bogus\""));
        assert!(read(serde_json::json!({ "references": true, "stamp": true, "path": "/x/note.orb" })).contains("one of inspect, loaded, embeds, resolve, stamp, references, findings per call"));
        assert!(read(serde_json::json!({ "references": true, "path": "/nowhere/note.orb" })).contains("Failed to read"));
    }

    #[test]
    fn read_with_findings_surfaces_the_l1_warnings_the_lowered_program_loses() {
        let body = "orbital Foo {\n  entity Bar [runtime] {\n    id : string!\n  }\n}\n";
        let options = from_json(serde_json::json!({ "findings": true })).unwrap();
        let read = |text: String| json(&ProgramHost.run("program/read", &[Value::string(text), options.clone()]).expect("reads"));
        let legacy = read(format!("app Foo \"1.0.0\"\n{body}"));
        let codes: Vec<&str> = legacy.as_array().into_iter().flatten().filter_map(|f| f["code"].as_str()).collect();
        assert_eq!(codes, ["ORB_L_APP_HEADER_LEGACY", "ORB_L_APP_HEADER_DESCRIPTION_MISSING"], "{legacy}");
        assert_eq!(legacy[0]["severity"], "warning");
        assert_eq!(legacy[0]["path"], "app:1");
        assert_eq!(
            read(format!("app Foo [version: \"1.0.0\", description: \"x\"]\n{body}")),
            serde_json::json!([]),
            "control: the bracket header with a description is clean"
        );
        let report_input = serde_json::json!({ "findings": legacy });
        assert!(orbital_core::json_value::from_json_value::<Vec<orbital_compiler::phases::validation::report::ProgramFinding>>(&report_input["findings"]).is_ok(), "the list feeds program/validate's `findings` as is");
    }

    #[test]
    fn read_with_resolve_refuses_a_relative_path() {
        let options = from_json(serde_json::json!({ "resolve": true, "path": "note.lolo" })).unwrap();
        let error = ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).unwrap_err();
        assert!(error.message.contains("absolute `path`"), "{}", error.message);
    }

    fn text_of(value: &serde_json::Value, key: &str) -> String {
        value[key].as_str().unwrap_or_else(|| panic!("`{key}` in {value}")).to_string()
    }

    #[test]
    fn print_with_a_target_answers_what_orb_emit_prints_and_each_target_differs() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let path = file.display().to_string();
        let orb = json(&print_with(serde_json::json!({ "target": "orb", "path": path })).expect("emits orb"));
        let expected = format!("{}\n", orb_text(NOTE, &path));
        assert_eq!(text_of(&orb, "text"), expected, "the bytes `orb emit orb` prints");
        assert_eq!(text_of(&orb, "stderr"), "");
        let lolo = json(&print_with(serde_json::json!({ "target": "lolo", "path": path })).expect("emits lolo"));
        let expected = format!("{}\n", lolo_text(NOTE, &path).unwrap());
        assert_eq!(text_of(&lolo, "text"), expected, "the bytes `orb emit lolo` prints");
        assert_ne!(text_of(&lolo, "text"), text_of(&orb, "text"), "control: the target picks the output");
    }

    #[test]
    fn print_with_a_target_and_output_writes_the_file_and_prints_nothing() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let out = dir.path().join("note.orb");
        let answer = json(
            &print_with(serde_json::json!({ "target": "orb", "path": file.display().to_string(), "output": out.display().to_string() }))
                .expect("emits"),
        );
        assert_eq!(text_of(&answer, "text"), "");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), orb_text(NOTE, &file.display().to_string()));
    }

    #[test]
    fn control_print_with_a_target_refuses_a_relative_path_an_unknown_option_and_a_lone_key_half() {
        let refusal = |options: serde_json::Value| print_with(options).unwrap_err().message;
        assert!(refusal(serde_json::json!({ "target": "orb", "path": "note.lolo" })).contains("absolute `path`"));
        assert!(refusal(serde_json::json!({ "target": "orb", "path": "/x/note.lolo", "node": "a" })).contains("unsupported option \"node\""));
        assert!(refusal(serde_json::json!({ "target": "java", "path": "/x/note.lolo" })).contains("not one of the accepted values"));
        assert!(refusal(serde_json::json!({ "target": "manifest", "path": "/x/n.lolo", "signKey": "/k" })).contains("go together"));
        assert!(refusal(serde_json::json!({ "target": "orb", "path": "/x/n.lolo", "documentVersion": 2 })).contains("needs `inspectSource`"));
        assert!(refusal(serde_json::json!({ "target": "orb", "path": "/nowhere/missing.lolo" })).contains("Failed to read"));
    }

    /// G-ORBITAL-CORE-376: validate reads the stamped program as the `$def` document (a part held in several places
    /// written once), and its verdict is the one the written-out text gets.
    #[test]
    fn validate_reads_the_stamped_program_as_its_shared_document() {
        let repeated = NOTE.replace(
            "(render-ui main { type: \"typography\", content: @entity.text })",
            "(render-ui main { type: \"typography\", content: @entity.text })\n        (render-ui main { type: \"typography\", content: @entity.text })",
        );
        let program = orb_value(&repeated, "note.lolo", &Default::default()).expect("lowers");
        let document = orbital_core::json_value::program_document(&crate::utils::parse_schema_auto(&repeated, "note.lolo").unwrap()).unwrap();
        assert!(document.contains("\"$def\""), "the fixture repeats a part");
        let answer = json(&ProgramHost.run("program/validate", &[from_json(program).unwrap()]).expect("validates"));
        assert_eq!(answer["valid"], serde_json::Value::Bool(true), "{answer}");
        assert_eq!(answer["errors"], serde_json::json!([]));
    }

    #[test]
    fn control_validate_finds_the_same_in_the_document_as_in_the_written_out_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut found = 0;
        let clean = crate::utils::parse_schema_auto(NOTE, "note.lolo").expect("lowers");
        let mut broken = clean.clone();
        if let orbital_core::schema::TraitReference::Inline(def) = &mut broken.orbitals[0].traits[0] {
            std::sync::Arc::make_mut(def).state_machine.transitions[0].to = "nowhere".to_string();
        }
        for (n, schema) in [clean, broken].iter().enumerate() {
            let text_path = dir.path().join(format!("text{n}.orb"));
            std::fs::write(&text_path, stamped_text(schema).unwrap()).unwrap();
            let doc_path = dir.path().join(format!("doc{n}.orb"));
            std::fs::write(&doc_path, orbital_core::json_value::program_document(schema).unwrap()).unwrap();
            let report = |path: &Path| serde_json::to_value(crate::utils::validation::validation_report(path, None, None, true, &[]).unwrap()).unwrap();
            let (text, doc) = (report(&text_path), report(&doc_path));
            assert_eq!(doc["errors"], text["errors"], "program {n}");
            assert_eq!(doc["warnings"], text["warnings"], "program {n}");
            assert_eq!(doc["valid"], text["valid"], "program {n}");
            found += doc["errors"].as_array().map_or(0, Vec::len) + doc["warnings"].as_array().map_or(0, Vec::len);
        }
        assert!(found > 0, "the second program has a finding to compare");
    }

    #[test]
    fn read_with_stamp_answers_what_orb_stamp_prints_and_writes_output_when_given() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let orb = dir.path().join("note.orb");
        std::fs::write(&orb, orb_text(NOTE, "note.lolo")).unwrap();
        let options = from_json(serde_json::json!({ "stamp": true, "path": orb.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("stamps"));
        let expected = stamped_json(&orb, None, None).expect("orb stamp");
        assert_eq!(answer["text"], serde_json::Value::String(expected.clone()));
        assert_eq!(answer["program"], orbital_core::json_value::from_json_str::<serde_json::Value>(&expected).unwrap());
        let out = dir.path().join("stamped.orb");
        let options = from_json(serde_json::json!({
            "stamp": true, "path": orb.display().to_string(), "prior": orb.display().to_string(), "output": out.display().to_string()
        }))
        .unwrap();
        let written = json(&ProgramHost.run("program/read", &[Value::String(String::new().into()), options]).expect("stamps"));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), text_of(&written, "text"), "--output writes the stamped text");
        let with_prior = stamped_json(&orb, Some(&orb), None).unwrap();
        assert_eq!(text_of(&written, "text"), with_prior, "--prior anchors the ids");
    }

    #[test]
    fn control_read_with_stamp_refuses_a_relative_path_an_unknown_option_and_a_missing_file() {
        let read = |options: serde_json::Value| {
            ProgramHost
                .run("program/read", &[Value::String(String::new().into()), from_json(options).unwrap()])
                .unwrap_err()
                .message
        };
        assert!(read(serde_json::json!({ "stamp": true, "path": "note.orb" })).contains("absolute `path`"));
        assert!(read(serde_json::json!({ "stamp": true, "path": "/x/note.orb", "resolve": true })).contains("unsupported option \"resolve\""));
        assert!(read(serde_json::json!({ "stamp": true, "path": "/nowhere/note.orb" })).contains("Failed to read"));
    }

    fn generate_with(options: serde_json::Value) -> Result<Value, SubstrateFailure> {
        ProgramHost.run("program/eval", &[Value::Null, from_json(options).unwrap()])
    }

    #[test]
    fn program_validate_and_program_eval_refuse_the_retired_final_option_alike() {
        let options = from_json(serde_json::json!({ "final": true })).unwrap();
        let validated = ProgramHost.validate(serde_json::json!({ "name": "app", "orbitals": [] }), Some(&options)).unwrap_err().message;
        assert!(validated.contains("unsupported option \"final\""), "{validated}");
        let program = from_json(serde_json::json!({ "name": "app", "orbitals": [] })).unwrap();
        let evaluated = ProgramHost.run("program/eval", &[program, options]).unwrap_err().message;
        assert!(evaluated.contains("unsupported option \"final\""), "{evaluated}");
    }

    #[test]
    fn a_shells_prebuilt_web_client_is_copied_into_the_output_with_its_nested_assets() {
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(built.join("assets/fonts")).unwrap();
        std::fs::write(built.join("index.html"), "<html></html>").unwrap();
        std::fs::write(built.join("assets/fonts/a.woff2"), "font").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(out.path().join("packages/client/public")).unwrap();
        std::fs::write(out.path().join("packages/client/public/client.json"), "{}").unwrap();
        std::fs::write(out.path().join("packages/client/public/program.client.orb"), "{\"name\":\"app\"}").unwrap();
        let copied = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(copied, out.path().join("web-client"));
        assert_eq!(std::fs::read_to_string(copied.join("index.html")).unwrap(), "<html></html>");
        assert_eq!(std::fs::read_to_string(copied.join("assets/fonts/a.woff2")).unwrap(), "font");
        assert_eq!(std::fs::read_to_string(copied.join("program.client.orb")).unwrap(), "{\"name\":\"app\"}");
        let report = orbital_compiler::mixed::CompileReport { files: 3, ..Default::default() };
        let answer = generate_answer(&report, Some(&copied));
        assert_eq!(answer["webClient"], copied.display().to_string());
        assert!(generate_answer(&report, None).get("webClient").is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn a_declared_boot_loader_is_in_the_page_the_box_sends_before_the_root() {
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(built.join("index.html"), "<html><body><div id=\"root\"></div></body></html>").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(out.path().join("packages/client/public")).unwrap();
        std::fs::write(out.path().join("packages/client/public/client.json"), "{}").unwrap();
        std::fs::write(out.path().join("packages/client/public/boot-loader.html"), "<div data-orb-boot-static=\"\"><div data-orb-loader=\"\"></div></div>\n").unwrap();
        let copied = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(
            std::fs::read_to_string(copied.join("index.html")).unwrap(),
            "<html><body><div data-orb-boot-static=\"\"><div data-orb-loader=\"\"></div></div><div id=\"root\"></div></body></html>"
        );
    }

    #[test]
    fn the_declared_loader_is_the_trait_whose_init_renders_a_loading_state_until_ready() {
        let program = |until_ready: bool| -> orbital_core::OrbitalSchema { orbital_core::schema::parse_schema(&serde_json::json!({ "name": "P", "orbitals": [{ "name": "Main", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] }, "traits": [
            { "name": "Other", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
            { "name": "Loader", "stateMachine": { "states": [{ "name": "a" }, { "name": "shown", "isInitial": true }], "transitions": [
                { "from": "shown", "to": "shown", "event": "INIT", "effects": [["when", true, ["render-ui", "center", { "type": "loading-state", "untilReady": until_ready }]]] }] } }] }] }).to_string()).expect("parses") };
        assert_eq!(declared_loader_trait(&program(true)), Some(("Loader".to_string(), "shown".to_string())));
        assert_eq!(declared_loader_trait(&program(false)), None, "control: a loading-state that is not untilReady is not a boot loader");
    }

    #[test]
    fn the_declared_title_replaces_the_page_title_beside_the_loader() {
        let page = html_with_declared_title("<head><title>Almadar App</title></head>", "Tom & <Co>");
        assert_eq!(page, "<head><title>Tom &amp; &lt;Co&gt;</title></head>");
        assert_eq!(html_with_declared_title("<head></head>", "x"), "<head></head>", "control: a page with no title is left as built");
    }

    #[test]
    fn control_a_program_with_no_declared_loader_keeps_its_page_and_a_page_with_no_root_is_refused() {
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(built.join("index.html"), "<html><div id=\"root\"></div></html>").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(out.path().join("packages/client/public")).unwrap();
        std::fs::write(out.path().join("packages/client/public/client.json"), "{}").unwrap();
        let copied = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(std::fs::read_to_string(copied.join("index.html")).unwrap(), "<html><div id=\"root\"></div></html>");
        assert!(html_with_declared_loader("<html></html>", "<div></div>").is_err());
    }

    #[test]
    fn the_declared_loader_goes_into_the_pages_that_mount_the_client_and_no_other() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("boot-loader.html"), "<div data-orb-loader></div>").unwrap();
        std::fs::write(dir.path().join("index.html"), "<html><div id=\"root\"></div></html>").unwrap();
        std::fs::write(dir.path().join("native-sign-in.html"), "<html><p>signed in</p></html>").unwrap();
        page_with_declared_loader(dir.path()).expect("a page with no root is no reason to refuse");
        assert_eq!(std::fs::read_to_string(dir.path().join("index.html")).unwrap(), "<html><div data-orb-loader></div><div id=\"root\"></div></html>");
        assert_eq!(std::fs::read_to_string(dir.path().join("native-sign-in.html")).unwrap(), "<html><p>signed in</p></html>", "a page that mounts nothing keeps its body");
        std::fs::remove_file(dir.path().join("index.html")).unwrap();
        assert!(page_with_declared_loader(dir.path()).is_err(), "control: a declared loader that no page took is refused");
    }

    #[test]
    fn the_theme_font_preloads_go_into_the_head_of_the_pages_that_mount_the_client() {
        let page = "<html><head></head><div id=\"root\"></div></html>";
        let other = "<html><head></head><p>signed in</p></html>";
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("font-preload.html"), "<link data-font>").unwrap();
        std::fs::write(dir.path().join("index.html"), page).unwrap();
        std::fs::write(dir.path().join("native-sign-in.html"), other).unwrap();
        page_with_declared_loader(dir.path()).expect("preloads");
        assert_eq!(std::fs::read_to_string(dir.path().join("index.html")).unwrap(), "<html><head><link data-font></head><div id=\"root\"></div></html>");
        assert_eq!(std::fs::read_to_string(dir.path().join("native-sign-in.html")).unwrap(), other);
        std::fs::write(dir.path().join("font-preload.html"), "").unwrap();
        std::fs::write(dir.path().join("index.html"), page).unwrap();
        page_with_declared_loader(dir.path()).expect("nothing to preload");
        assert_eq!(std::fs::read_to_string(dir.path().join("index.html")).unwrap(), page, "control: an empty list changes no page");
        std::fs::write(dir.path().join("font-preload.html"), "<link data-font>").unwrap();
        std::fs::write(dir.path().join("headless.html"), "<div id=\"root\"></div>").unwrap();
        assert!(page_with_declared_loader(dir.path()).is_err(), "a mounting page with no </head> is refused");
    }

    #[cfg(unix)]
    #[test]
    fn a_served_web_client_links_the_shells_assets_and_the_runtime_overlay_never_writes_through() {
        use std::os::unix::fs::MetadataExt;
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(built.join("assets")).unwrap();
        std::fs::write(built.join("index.html"), "<html></html>").unwrap();
        std::fs::write(built.join("assets/app.js"), "shell").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(out.path().join("packages/client/public/assets")).unwrap();
        std::fs::write(out.path().join("packages/client/public/client.json"), "{}").unwrap();
        std::fs::write(out.path().join("packages/client/public/assets/app.js"), "program").unwrap();
        let copied = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(std::fs::read_to_string(copied.join("assets/app.js")).unwrap(), "program");
        assert_eq!(std::fs::read_to_string(built.join("assets/app.js")).unwrap(), "shell", "the installed client is untouched");
        std::fs::remove_file(out.path().join("packages/client/public/assets/app.js")).unwrap();
        let again = copy_web_client(Some(&built), out.path(), None).expect("copies again");
        assert_eq!(
            std::fs::metadata(built.join("assets/app.js")).unwrap().ino(),
            std::fs::metadata(again.join("assets/app.js")).unwrap().ino(),
            "the shell's asset is the installed file, not a second copy"
        );
    }

    fn built_shell_and_runtime(html: &str) -> (tempfile::TempDir, std::path::PathBuf, tempfile::TempDir) {
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(built.join("assets")).unwrap();
        std::fs::write(built.join("index.html"), html).unwrap();
        std::fs::write(built.join("native-sign-in.html"), "<script type=\"module\" src=\"./assets/nativeSignIn.js\"></script>").unwrap();
        std::fs::write(built.join("orbital-push-sw.js"), "sw").unwrap();
        std::fs::write(built.join("assets/main.js"), "main").unwrap();
        std::fs::write(built.join("assets/kernel.wasm"), "wasm").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        let public = out.path().join("packages/client/public");
        std::fs::create_dir_all(public.join("assets")).unwrap();
        std::fs::write(public.join("client.json"), "{}").unwrap();
        std::fs::write(public.join("themes.css"), "css").unwrap();
        std::fs::write(public.join("assets/program.abc.orb"), "{}").unwrap();
        (shell, built, out)
    }

    #[test]
    fn a_shell_origin_writes_the_runtime_files_and_pages_naming_the_shell_build_beside_it() {
        let (_shell, built, out) = built_shell_and_runtime(
            "<script type=\"module\" crossorigin src=\"./assets/main.js\"></script><link rel=\"stylesheet\" href=\"./assets/main.css\">",
        );
        let target = copy_web_client(Some(&built), out.path(), Some("https://shell.almadar.io")).expect("lays out");
        let builds: Vec<String> =
            std::fs::read_dir(out.path().join("web-shell")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(builds.len(), 1, "{builds:?}");
        let build = &builds[0];
        assert_eq!(build.len(), 16, "{build}");
        assert_eq!(
            std::fs::read_to_string(target.join("index.html")).unwrap(),
            format!("<script type=\"module\" crossorigin src=\"https://shell.almadar.io/{build}/assets/main.js\"></script><link rel=\"stylesheet\" href=\"https://shell.almadar.io/{build}/assets/main.css\">")
        );
        assert!(std::fs::read_to_string(target.join("native-sign-in.html")).unwrap().contains(&format!("src=\"https://shell.almadar.io/{build}/assets/nativeSignIn.js\"")));
        assert_eq!(std::fs::read_to_string(target.join("orbital-push-sw.js")).unwrap(), "sw");
        for runtime in ["client.json", "themes.css", "assets/program.abc.orb"] {
            assert!(target.join(runtime).is_file(), "{runtime}");
        }
        assert!(!target.join("assets/main.js").exists());
        assert!(!target.join("assets/kernel.wasm").exists());
        let shell = out.path().join("web-shell").join(build);
        assert_eq!(std::fs::read_to_string(shell.join("assets/main.js")).unwrap(), "main");
        assert_eq!(std::fs::read_to_string(shell.join("assets/kernel.wasm")).unwrap(), "wasm");
        assert!(!shell.join("index.html").exists() && !shell.join("orbital-push-sw.js").exists());
    }

    #[test]
    fn the_shell_build_is_named_by_its_content() {
        let html = "<script type=\"module\" src=\"./assets/main.js\"></script>";
        let build_of = |built: &Path, out: &Path| {
            copy_web_client(Some(built), out, Some("https://shell.almadar.io/")).expect("lays out");
            let mut names: Vec<String> =
                std::fs::read_dir(out.join("web-shell")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            assert_eq!(names.len(), 1, "an earlier build's folder stays: {names:?}");
            names.remove(0)
        };
        let (_shell, built, out) = built_shell_and_runtime(html);
        let first = build_of(&built, out.path());
        assert_eq!(build_of(&built, out.path()), first, "the same shell names the same build");
        std::fs::write(built.join("index.html"), "<script type=\"module\" src=\"./assets/main.js\" data-x></script>").unwrap();
        assert_eq!(build_of(&built, out.path()), first, "control: a page is the app's, not the build's");
        std::fs::write(built.join("assets/kernel.wasm"), "wasm2").unwrap();
        assert_ne!(build_of(&built, out.path()), first, "a changed asset is another build");
    }

    #[test]
    fn without_a_shell_origin_the_shell_is_copied_and_its_pages_name_the_site_root() {
        let (_shell, built, out) = built_shell_and_runtime("<script type=\"module\" src=\"./assets/main.js\"></script>");
        let target = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(std::fs::read_to_string(target.join("index.html")).unwrap(), "<script type=\"module\" src=\"/assets/main.js\"></script>");
        assert!(std::fs::read_to_string(target.join("native-sign-in.html")).unwrap().contains("src=\"/assets/nativeSignIn.js\""));
        assert_eq!(std::fs::read_to_string(target.join("assets/main.js")).unwrap(), "main");
        assert_eq!(std::fs::read_to_string(target.join("assets/kernel.wasm")).unwrap(), "wasm");
        assert!(target.join("client.json").is_file());
        assert!(!out.path().join("web-shell").exists());
    }

    #[test]
    fn control_without_a_shell_origin_a_shell_built_for_the_site_root_is_copied_as_it_is() {
        let html = "<script type=\"module\" src=\"/assets/main.js\"></script>";
        let (_shell, built, out) = built_shell_and_runtime(html);
        let target = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert_eq!(std::fs::read_to_string(target.join("index.html")).unwrap(), html);
    }

    #[test]
    fn control_a_shell_origin_refuses_a_shell_built_for_the_site_root_and_an_origin_that_is_not_a_url() {
        let (_shell, built, out) = built_shell_and_runtime("<script type=\"module\" src=\"/assets/main.js\"></script>");
        let root_built = copy_web_client(Some(&built), out.path(), Some("https://shell.almadar.io")).unwrap_err().message;
        assert!(root_built.contains("--base ./"), "{root_built}");
        let (_shell, built, out) = built_shell_and_runtime("<script type=\"module\" src=\"./assets/main.js\"></script>");
        for origin in ["shell.almadar.io", "https://", "ftp://shell.almadar.io", "https://shell.almadar.io/?x=1"] {
            let refused = copy_web_client(Some(&built), out.path(), Some(origin)).unwrap_err().message;
            assert!(refused.contains("absolute http(s) URL"), "{origin}: {refused}");
        }
    }

    #[test]
    fn a_shell_origin_without_the_web_client_is_refused() {
        let refusal = generate_with(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "typescript", "shellOrigin": "https://shell.almadar.io" } }))
            .unwrap_err()
            .message;
        assert!(refusal.contains("only with `webClient`"), "{refusal}");
    }

    #[test]
    fn g_orbital_shell_typescript_142_a_rebuild_clears_the_previous_clients_assets() {
        let shell = tempfile::tempdir().expect("tempdir");
        let built = shell.path().join("almadar-web-client");
        std::fs::create_dir_all(built.join("assets")).unwrap();
        std::fs::write(built.join("index.html"), "<html></html>").unwrap();
        std::fs::write(built.join("assets/app-new.js"), "new").unwrap();
        let out = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(out.path().join("packages/client/public")).unwrap();
        std::fs::write(out.path().join("packages/client/public/client.json"), "{}").unwrap();
        std::fs::create_dir_all(out.path().join("web-client/assets")).unwrap();
        std::fs::write(out.path().join("web-client/assets/app-old.js"), "old").unwrap();
        let copied = copy_web_client(Some(&built), out.path(), None).expect("copies");
        assert!(!copied.join("assets/app-old.js").exists(), "a hashed asset of an earlier build stays");
        assert_eq!(std::fs::read_to_string(copied.join("assets/app-new.js")).unwrap(), "new");
        let again = copy_web_client(Some(&built), out.path(), None).expect("copies again");
        assert_eq!(std::fs::read_to_string(again.join("assets/app-new.js")).unwrap(), "new");
    }

    #[test]
    fn control_no_built_client_or_no_client_mode_files_is_refused() {
        let out = tempfile::tempdir().expect("tempdir");
        let none = copy_web_client(None, out.path(), None).unwrap_err().message;
        assert!(none.contains("ships no prebuilt web client"), "{none}");
        let shell = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(shell.path().join("assets")).unwrap();
        let unbuilt = copy_web_client(Some(shell.path()), out.path(), None).unwrap_err().message;
        assert!(unbuilt.contains("holds no index.html"), "{unbuilt}");
        assert!(!out.path().join("web-client").exists());
        std::fs::write(shell.path().join("index.html"), "<html></html>").unwrap();
        let unprojected = copy_web_client(Some(shell.path()), out.path(), None).unwrap_err().message;
        assert!(unprojected.contains("wrote no client.json"), "{unprojected}");
    }

    #[test]
    fn control_eval_with_generate_refuses_a_relative_path_an_unknown_option_and_a_missing_shell() {
        let refusal = |options: serde_json::Value| generate_with(options).unwrap_err().message;
        assert!(refusal(serde_json::json!({ "generate": { "path": "n.lolo", "output": "/o", "shell": "typescript" } })).contains("absolute `path`"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "o", "shell": "typescript" } })).contains("absolute `output`"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "typescript", "verbose": true } })).contains("unsupported option \"verbose\""));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o" } })).contains("needs the `shell`"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.orb", "output": "/o", "shell": "typescript", "source": "app.lolo" } })).contains("absolute `source`"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "cobol" } })).contains("not one of the accepted values"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "android", "renderer": "native-gpu2" } })).contains("`renderer` \"native-gpu2\" is not one of the accepted values"));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "typescript" }, "final": true })).contains("unsupported option \"final\""));
        assert!(refusal(serde_json::json!({ "generate": { "path": "/nowhere/n.lolo", "output": "/o", "shell": "typescript" } })).contains("program/eval:"));
    }

    #[test]
    fn a_generate_without_the_programs_theme_sheet_is_refused_and_a_malformed_one_too() {
        let refusal = |options: serde_json::Value| generate_with(options).unwrap_err().message;
        let missing = refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "typescript" } }));
        assert!(missing.contains("needs the program's `themeSheet`"), "{missing}");
        let malformed = refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "output": "/o", "shell": "typescript", "themeSheet": { "css": 1 } } }));
        assert!(malformed.contains("`themeSheet` is not a theme sheet"), "{malformed}");
        let inputs = refusal(serde_json::json!({ "generate": { "path": "/n.lolo", "themeInputs": true, "output": "/o" } }));
        assert!(inputs.contains("unsupported option \"output\" with `generate themeInputs`"), "{inputs}");
    }

    #[test]
    fn the_theme_inputs_of_a_program_are_its_declared_themes_and_the_default_preset_it_carries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = |theme: &str| {
            let file = dir.path().join(format!("{}.orb", theme.len()));
            let mut schema = orbital_core::schema::parse_schema(&format!(r#"{{"name":"t","orbitals":[]{theme}}}"#)).expect("parses");
            orbital_core::runtime::theme::carry_theme_definitions(&mut schema, orbital_core::runtime::theme::ThemePresets::installed());
            std::fs::write(&file, serde_json::to_string(&schema).unwrap()).unwrap();
            file
        };
        let inputs = |file: &Path| theme_inputs(&serde_json::json!({ "path": file.display().to_string(), "themeInputs": true })).expect("reads");
        let declared = inputs(&program(r#","theme":"almadar-dark""#));
        assert_eq!(declared["declared"][0]["name"], "almadar", "{declared}");
        assert_eq!(declared["defaults"][0]["name"], orbital_core::runtime::theme::DEFAULT_THEME_BASE, "{declared}");
        let none = inputs(&program(""));
        assert!(none["declared"].as_array().is_some_and(Vec::is_empty), "control: no declared theme, no declared definition: {none}");
        assert_eq!(none["defaults"][0]["name"], orbital_core::runtime::theme::DEFAULT_THEME_BASE);
    }

    #[test]
    fn step_with_a_raw_report_is_what_orb_execute_steps_prints() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let source = NOTE.to_string();
        let program = ProgramHost.run("program/read", &[Value::String(source.into())]).expect("reads");
        let steps = serde_json::json!([{ "trait": "NoteView", "event": "INIT" }]);
        let raw = from_json(serde_json::json!({ "report": "raw" })).unwrap();
        let answer = json(&ProgramHost.run("program/step", &[program.clone(), from_json(steps.clone()).unwrap(), raw]).expect("steps"));
        let dir = tempfile::tempdir().expect("tempdir");
        let orb = dir.path().join("program.orb");
        std::fs::write(&orb, json(&program).to_string()).unwrap();
        let expected = serde_json::to_value(run_cascade(&orb, &orb, &steps, CascadeOptions { live: false, cost: false, keep_states: true, memory_store: false, entity_after: true }, &orbital_core::read_set::ReadRecorder::new()).expect("execute --steps")).unwrap();
        assert_eq!(answer, expected);
        assert_eq!(answer["success"], true, "{answer}");
    }

    #[test]
    fn step_cost_must_be_a_boolean_and_without_a_counting_allocator_no_step_carries_a_cost() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let program = ProgramHost.run("program/read", &[Value::String(NOTE.to_string().into())]).expect("reads");
        let steps = from_json(serde_json::json!([{ "trait": "NoteView", "event": "INIT" }])).unwrap();
        let refused = ProgramHost
            .run("program/step", &[program.clone(), steps.clone(), from_json(serde_json::json!({ "report": "raw", "cost": "yes" })).unwrap()])
            .unwrap_err();
        assert!(refused.message.contains("options.cost must be a boolean"), "{}", refused.message);
        let answer = json(
            &ProgramHost
                .run("program/step", &[program, steps, from_json(serde_json::json!({ "report": "raw", "cost": true })).unwrap()])
                .expect("steps"),
        );
        assert_eq!(answer["success"], true, "{answer}");
        let outcome = &answer["steps"][0]["outcomes"][0];
        assert!(outcome.get("cost").is_none(), "this test binary counts no allocations, so cost is absent, never zero: {outcome}");
    }

    #[test]
    fn control_a_reshaped_step_still_needs_its_from_and_report_takes_only_raw() {
        let source = NOTE.to_string();
        let program = ProgramHost.run("program/read", &[Value::String(source.into())]).expect("reads");
        let steps = from_json(serde_json::json!([{ "orbital": "NoteOrbital", "trait": "NoteView", "event": "INIT" }])).unwrap();
        let error = ProgramHost.run("program/step", &[program.clone(), steps.clone()]).unwrap_err();
        assert!(error.message.contains("needs a from"), "{}", error.message);
        let wrong = from_json(serde_json::json!({ "report": "full" })).unwrap();
        let error = ProgramHost.run("program/step", &[program, steps, wrong]).unwrap_err();
        assert!(error.message.contains("must be \"raw\""), "{}", error.message);
    }

    #[test]
    fn resolve_with_path_answers_what_orb_behaviors_which_prints() {
        let spec = "std/behaviors/std-button";
        let value = from_json(serde_json::json!({ "behavior": spec })).unwrap();
        let options = from_json(serde_json::json!({ "path": true })).unwrap();
        let answer = ProgramHost.run("behavior/resolve", &[value, options]);
        match which(spec).expect("packages discover") {
            Ok((path, owner)) => assert_eq!(
                json(&answer.expect("resolves")),
                serde_json::json!({ "path": path.display().to_string(), "owner": owner })
            ),
            Err(refusal) => assert!(answer.unwrap_err().message.contains(&refusal)),
        }
    }

    #[test]
    fn resolve_with_expects_answers_what_orb_behaviors_expects_prints() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let orb = dir.path().join("note.orb");
        let program = ProgramHost.run("program/read", &[Value::String(NOTE.to_string().into())]).expect("reads");
        std::fs::write(&orb, json(&program).to_string()).unwrap();
        let spec = orb.display().to_string();
        let value = from_json(serde_json::json!({ "behavior": spec })).unwrap();
        let options = from_json(serde_json::json!({ "expects": true })).unwrap();
        let answer = json(&ProgramHost.run("behavior/resolve", &[value, options]).expect("derives"));
        assert_eq!(answer, reflect::expectations(&spec).unwrap());
        assert!(answer.get("NoteOrbital").is_some(), "{answer}");
    }

    #[test]
    fn control_resolve_with_path_refuses_a_value_naming_no_behavior() {
        let options = from_json(serde_json::json!({ "path": true })).unwrap();
        let error = ProgramHost.run("behavior/resolve", &[Value::Null, options]).unwrap_err();
        assert!(error.message.contains("naming its behavior"), "{}", error.message);
    }

    #[test]
    fn validate_with_a_report_answers_what_orb_validate_json_prints() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "report": true, "path": file.display().to_string() })).unwrap();
        let answer = json(&ProgramHost.run("program/validate", &[Value::Null, options]).expect("reports"));
        let expected = serde_json::to_value(crate::utils::validation::validation_report(&file, None, None, false, &[]).unwrap()).unwrap();
        assert_eq!(answer, expected);
        assert!(answer.get("valid").is_some(), "{answer}");
    }

    #[test]
    fn validate_with_findings_positions_each_lint_finding_like_a_compiler_finding() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let report = |findings: serde_json::Value| {
            let options = from_json(serde_json::json!({ "report": true, "path": file.display().to_string(), "findings": findings })).unwrap();
            ProgramHost.run("program/validate", &[Value::Null, options]).map(|v| json(&v))
        };
        let plain = report(serde_json::json!([])).expect("reports");
        let expected = serde_json::to_value(crate::utils::validation::validation_report(&file, None, None, false, &[]).unwrap()).unwrap();
        assert_eq!(plain, expected, "control: no findings leave the report as it is");
        let with = report(serde_json::json!([
            { "code": "ORB_LINT_E", "path": "orbitals[0].traits[0]", "message": "m", "suggestion": "", "severity": "error", "validValues": ["a", "b"] },
            { "code": "ORB_LINT_W", "path": "orbitals[0]", "message": "w", "suggestion": "s", "severity": "warning" }
        ]))
        .expect("reports");
        let error = with["errors"].as_array().unwrap().iter().find(|e| e["code"] == "ORB_LINT_E").expect("the lint error joins errors");
        assert!(error["line"].is_number() && error["column"].is_number(), "positioned: {error}");
        assert!(error.get("suggestion").is_none(), "an empty suggestion is left out: {error}");
        assert_eq!(error["validValues"], serde_json::json!(["a", "b"]), "the closed set travels with the finding");
        assert!(with["warnings"].as_array().unwrap().iter().all(|w| w.get("validValues").is_none()), "control: a finding without one carries none");
        assert_eq!(with["valid"], false, "an error-severity finding fails the report");
        let warning = with["warnings"].as_array().unwrap().iter().find(|w| w["code"] == "ORB_LINT_W").expect("the lint warning joins warnings");
        assert_eq!(warning["suggestion"], "s");
        assert!(warning["line"].is_number(), "positioned: {warning}");
        let refused = report(serde_json::json!([{ "code": "X", "path": "p", "message": "m", "severity": "fatal" }])).unwrap_err();
        assert!(refused.message.contains("`findings` must be a list"), "{}", refused.message);
    }

    #[test]
    fn a_finding_carries_its_structured_entity_and_field_into_the_report() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("note.lolo");
        std::fs::write(&file, NOTE).unwrap();
        let options = from_json(serde_json::json!({ "report": true, "path": file.display().to_string(), "findings": [
            { "code": "ORB_LINT_E", "path": "orbitals[0]", "message": "m", "suggestion": "", "severity": "error", "entity": "Other", "field": "otherId" },
            { "code": "ORB_LINT_W", "path": "orbitals[0]", "message": "w", "suggestion": "", "severity": "warning", "entity": "Other" },
            { "code": "ORB_LINT_P", "path": "orbitals[0]", "message": "p", "suggestion": "", "severity": "warning" }
        ] })).unwrap();
        let report = ProgramHost.run("program/validate", &[Value::Null, options]).map(|v| json(&v)).expect("reports");
        let error = report["errors"].as_array().unwrap().iter().find(|e| e["code"] == "ORB_LINT_E").expect("error");
        assert_eq!((error["entity"].as_str(), error["field"].as_str()), (Some("Other"), Some("otherId")));
        let warnings = report["warnings"].as_array().unwrap();
        let warned = warnings.iter().find(|w| w["code"] == "ORB_LINT_W").expect("warning");
        assert_eq!(warned["entity"], "Other");
        assert!(warned.get("field").is_none(), "unset members stay out: {warned}");
        let plain = warnings.iter().find(|w| w["code"] == "ORB_LINT_P").expect("control");
        assert!(plain.get("entity").is_none(), "control: a finding with no entity carries none: {plain}");
    }

    #[test]
    fn a_lint_error_keeps_the_compile_step_from_restating_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ghost.orb");
        std::fs::write(
            &file,
            serde_json::json!({ "name": "ghost", "version": "1.0.0", "orbitals": [{ "name": "Notes",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "owner", "type": "relation", "relation": { "entity": "Ghost", "cardinality": "one" } }
                ] }, "traits": [], "pages": [] }] })
            .to_string(),
        )
        .unwrap();
        let codes = |findings: serde_json::Value| {
            let options = from_json(serde_json::json!({ "report": true, "path": file.display().to_string(), "findings": findings })).unwrap();
            let report = json(&ProgramHost.run("program/validate", &[Value::Null, options]).expect("reports"));
            report["errors"].as_array().into_iter().flatten().map(|e| e["code"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()
        };
        let relation = serde_json::json!({ "code": "ORB_E_INVALID_RELATION", "path": "orbitals[0].entity.fields[1].relation.entity", "message": "Relation target entity 'Ghost' does not exist", "severity": "error" });
        let with = codes(serde_json::json!([relation]));
        assert!(with.contains(&"ORB_E_INVALID_RELATION".to_string()), "{with:?}");
        assert!(!with.contains(&"COMPILATION_ERROR".to_string()), "the compile step only restates the lint error: {with:?}");
        let without = codes(serde_json::json!([]));
        assert!(without.contains(&"COMPILATION_ERROR".to_string()), "control: with no finding the compile step still reports: {without:?}");
        let warned = codes(serde_json::json!([{ "code": "ORB_LINT_W", "path": "orbitals[0]", "message": "w", "severity": "warning" }]));
        assert!(warned.contains(&"COMPILATION_ERROR".to_string()), "control: a warning does not hold the compile step back: {warned:?}");
    }

    #[test]
    fn control_validate_report_refuses_a_relative_path_and_an_unknown_option() {
        let relative = from_json(serde_json::json!({ "report": true, "path": "note.lolo" })).unwrap();
        assert!(ProgramHost.run("program/validate", &[Value::Null, relative]).unwrap_err().message.contains("absolute `path`"));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.lolo").display().to_string();
        let unknown = from_json(serde_json::json!({ "report": true, "path": path, "prior": {} })).unwrap();
        assert!(ProgramHost.run("program/validate", &[Value::Null, unknown]).unwrap_err().message.contains("unsupported option"));
    }

    #[test]
    fn validate_with_catalogs_answers_the_catalog_findings_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("locales/en")).unwrap();
        let file = dir.path().join("probe.orb");
        std::fs::write(
            &file,
            serde_json::json!({ "name": "probe", "version": "1.0.0", "locales": ["en"], "orbitals": [{ "name": "Probe",
                "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
                "traits": [{ "name": "Counter", "linkedEntity": "Item", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }],
                  "transitions": [{ "from": "idle", "to": "nowhere", "event": "GO", "effects": [["render-ui", "main", { "type": "alert", "title": ["i18n/t", "probe:hello"] }]] }] } }] }] })
            .to_string(),
        )
        .unwrap();
        let path = file.display().to_string();
        let codes = |options: serde_json::Value| {
            let report = json(&ProgramHost.run("program/validate", &[Value::Null, from_json(options).unwrap()]).expect("reports"));
            report["errors"].as_array().into_iter().flatten().map(|e| e["code"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()
        };
        assert_eq!(codes(serde_json::json!({ "report": true, "path": path, "catalogs": true })), vec!["ORB_I18N_KEY_MISSING".to_string()]);
        std::fs::write(dir.path().join("locales/en/probe.json"), r#"{"hello":"Hi"}"#).unwrap();
        assert!(codes(serde_json::json!({ "report": true, "path": path, "catalogs": true })).is_empty(), "control: the catalog holds the key");
        assert!(!codes(serde_json::json!({ "report": true, "path": path, "catalogs": false })).is_empty(), "control: the full report sees the unknown state");
        let mixed = from_json(serde_json::json!({ "report": true, "path": path, "catalogs": true, "findings": [] })).unwrap();
        assert!(ProgramHost.run("program/validate", &[Value::Null, mixed]).unwrap_err().message.contains("takes no `findings`"));
    }

    fn prepare_probe(dir: &Path, to: &str) -> String {
        let file = dir.join("probe.orb");
        std::fs::write(
            &file,
            serde_json::json!({ "name": "probe", "version": "1.0.0", "orbitals": [{ "name": "Probe",
                "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
                "traits": [{ "name": "Counter", "linkedEntity": "Item", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }],
                  "transitions": [{ "from": "idle", "to": to, "event": "GO", "effects": [] }] } }] }] })
            .to_string(),
        )
        .unwrap();
        file.display().to_string()
    }

    fn validated(options: serde_json::Value) -> serde_json::Value {
        json(&ProgramHost.run("program/validate", &[Value::Null, from_json(options).unwrap()]).expect("reports"))
    }

    #[test]
    fn a_prepared_report_completed_with_the_lint_findings_is_the_report_validated_with_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let findings = serde_json::json!([{ "code": "LINT_X", "path": "orbitals[0]", "message": "m", "suggestion": "", "severity": "warning" },
            { "code": "LINT_Y", "path": "orbitals[0]", "message": "m", "suggestion": "", "severity": "error" }]);
        for to in ["idle", "nowhere"] {
            let path = prepare_probe(dir.path(), to);
            let plain = validated(serde_json::json!({ "report": true, "path": path, "findings": findings }));
            let alone = validated(serde_json::json!({ "report": true, "path": path, "prepare": true }));
            assert_eq!(alone, validated(serde_json::json!({ "report": true, "path": path })), "{to}: prepare answers the report without findings");
            validated(serde_json::json!({ "report": true, "path": path, "prepare": true }));
            assert_eq!(validated(serde_json::json!({ "report": true, "path": path, "findings": findings })), plain, "{to}");
        }
    }

    #[test]
    fn control_a_program_changed_after_its_prepare_is_validated_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = prepare_probe(dir.path(), "idle");
        let clean = validated(serde_json::json!({ "report": true, "path": path, "prepare": true }));
        assert!(clean["errors"].is_null(), "{clean}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        prepare_probe(dir.path(), "nowhere");
        let after = validated(serde_json::json!({ "report": true, "path": path, "findings": [] }));
        assert!(!after["errors"].as_array().expect("errors").is_empty(), "the edit is seen: {after}");
    }

    fn still_true(read: &orbital_core::read_set::ReadSet) -> bool {
        orbital_core::read_set::ReadRecorder::new().is_current(read)
    }

    /// What `program/validate` read for `options`, recorded as for a command whose answer may be kept.
    fn recorded(options: serde_json::Value) -> orbital_core::read_set::ReadSet {
        let reads = orbital_core::read_set::ReadRecorder::new();
        reads.begin();
        let host = RecordedProgramHost { reads: reads.clone(), running: Default::default() };
        host.run("program/validate", &[Value::Null, from_json(options).unwrap()]).expect("reports");
        reads.end()
    }

    #[test]
    fn a_report_prepared_beside_the_lint_names_the_files_it_read_so_the_answer_can_be_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = prepare_probe(dir.path(), "idle");
        let options = serde_json::json!({ "report": true, "path": path, "prepare": true });
        let read = recorded(options.clone());
        assert!(still_true(&read), "every file it read is unchanged");
        std::thread::sleep(std::time::Duration::from_millis(20));
        prepare_probe(dir.path(), "nowhere");
        assert!(!still_true(&read), "the program changed");
        let catalogs = recorded(serde_json::json!({ "report": true, "path": path, "catalogs": true }));
        assert!(!still_true(&catalogs), "control: an answer whose reads are not followed is never kept");
    }

    #[test]
    fn a_prepared_report_names_its_services_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = prepare_probe(dir.path(), "idle");
        let services = dir.path().join("services.json");
        std::fs::write(&services, r#"{"version":"1","services":{}}"#).unwrap();
        let read = recorded(serde_json::json!({ "report": true, "path": path, "prepare": true, "services": services.display().to_string() }));
        assert!(still_true(&read));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&services, r#"{"version":"2","services":{}}"#).unwrap();
        assert!(!still_true(&read), "the services file changed");
    }

    #[test]
    fn edge_a_prepare_takes_no_findings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = prepare_probe(dir.path(), "idle");
        let options = from_json(serde_json::json!({ "report": true, "path": path, "prepare": true, "findings": [{ "code": "X", "path": "", "message": "m", "severity": "error" }] })).unwrap();
        assert!(ProgramHost.run("program/validate", &[Value::Null, options]).unwrap_err().message.contains("`prepare`"));
    }

    fn print_with(options: serde_json::Value) -> Result<Value, SubstrateFailure> {
        ProgramHost.run("program/print", &[Value::Null, from_json(options).unwrap()])
    }

    #[test]
    fn g_std_690_print_takes_a_themes_sheet_and_refuses_one_that_is_not_a_sheet() {
        let message = |sheet: serde_json::Value| {
            print_with(serde_json::json!({ "target": "ts", "path": "/nowhere/a.lolo", "themeSheet": sheet })).unwrap_err().message
        };
        let malformed = message(serde_json::json!({ "css": 1 }));
        assert!(malformed.contains("`themeSheet` is not a theme sheet"), "{malformed}");
        let well_formed = message(serde_json::json!({ "css": "", "files": [], "blocks": [], "themes": [], "definitions": [] }));
        assert!(!well_formed.contains("themeSheet") && !well_formed.contains("unknown option"), "control: a sheet is an accepted option: {well_formed}");
    }

    #[test]
    fn print_of_source_keeps_its_comments_as_orb_format_does() {
        let commented = NOTE.replace("orbital NoteOrbital {", ";; the one note\norbital NoteOrbital {");
        let Value::String(text) = print_with(serde_json::json!({ "source": commented })).expect("prints") else {
            panic!("text")
        };
        assert!(text.contains(";; the one note"), "{text}");
        assert_eq!(text, formatted_text(&commented, "x").unwrap(), "the same bytes as orb format");
    }

    #[test]
    fn print_of_a_node_is_that_construct_and_nodes_is_every_match() {
        let Value::String(entity) = print_with(serde_json::json!({ "source": NOTE, "node": "orbitals[0].entity" })).expect("prints") else {
            panic!("text")
        };
        assert!(entity.starts_with("entity Note"), "{entity}");
        let fields = json(&print_with(serde_json::json!({ "source": NOTE, "nodes": "orbitals[0].entity.fields[*]" })).expect("prints"));
        assert_eq!(fields.as_array().map(Vec::len), Some(2), "{fields}");
    }

    #[test]
    fn print_refuses_a_node_without_source_a_wildcard_node_and_both_keys() {
        let message = |options| print_with(options).unwrap_err().message;
        assert!(message(serde_json::json!({ "node": "orbitals[0]" })).contains("missing"));
        assert!(message(serde_json::json!({ "source": NOTE, "node": "orbitals[*]" })).contains("use `nodes`"));
        assert!(message(serde_json::json!({ "source": NOTE, "node": "orbitals[0]", "nodes": "orbitals[*]" })).contains("not both"));
        assert!(message(serde_json::json!({ "source": NOTE, "node": "orbitals[3]" })).contains("out of range"));
    }

    #[test]
    fn validate_reports_the_validators_findings_and_a_bad_name_before_any_run() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = host
            .run("program/read", &[Value::String(NOTE.to_string().into())])
            .unwrap();
        let report = json(
            &host
                .run("program/validate", &[program.clone()])
                .expect("validates"),
        );
        assert!(
            report["errors"].is_array() && report["warnings"].is_array(),
            "{report}"
        );
        let mut renamed = json(&program);
        renamed["name"] = serde_json::json!("not a file name");
        let refused = json(
            &host
                .run("program/validate", &[from_json(renamed).unwrap()])
                .unwrap(),
        );
        assert_eq!(refused["valid"], false);
        assert_eq!(refused["errors"][0]["code"], "PROGRAM_NAME_INVALID");
    }

    /// `detail: "summary"` answers a whole behavior's app knobs and its orbitals' trait names only (P-049: the playground
    /// loader reads nothing else, and the full answer carries every trait's config, knobs and expectations).
    #[test]
    fn a_summary_describe_lists_the_traits_and_app_knobs_and_nothing_per_trait() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry" })).unwrap();
        let full = json(&ProgramHost.run("behavior/describe", &[value.clone()]).expect("describe"));
        let options = from_json(serde_json::json!({ "detail": "summary" })).unwrap();
        let summary = json(&ProgramHost.run("behavior/describe", &[value.clone(), options]).expect("summary"));
        assert_eq!(summary["behavior"], full["behavior"]);
        assert_eq!(summary["knobs"], full["knobs"]);
        let names = |d: &serde_json::Value| -> Vec<Vec<String>> {
            d["orbitals"].as_array().unwrap().iter().map(|o| o["traits"].as_array().unwrap().iter().map(|t| t["trait"].as_str().unwrap().to_string()).collect()).collect()
        };
        assert_eq!(names(&summary), names(&full));
        for orbital in summary["orbitals"].as_array().unwrap() {
            assert_eq!(orbital["value"], full["orbitals"][0]["value"]);
            assert!(orbital.get("expects").is_none(), "{orbital}");
            for t in orbital["traits"].as_array().unwrap() {
                assert!(t.get("knobs").is_none() && t.get("config").is_none(), "{t}");
            }
        }
        let emit_only = from_json(serde_json::json!({ "emit": { "success": "DESCRIBED", "failure": "DESCRIBE_FAILED" } })).unwrap();
        assert_eq!(json(&ProgramHost.run("behavior/describe", &[value, emit_only]).unwrap()), full, "control: without detail the answer is the full description");
    }

    #[test]
    fn the_behavior_ops_answer_what_the_behaviors_commands_print() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry" })).unwrap();
        let source = json(
            &host
                .run("behavior/source", &[value.clone()])
                .expect("source"),
        );
        let printed = reflect::source("almadar-std/std-retry").unwrap();
        assert_eq!(source, json(&from_json(printed).unwrap()));
        let described = json(
            &host
                .run("behavior/describe", &[value.clone()])
                .expect("describe"),
        );
        assert_eq!(described["behavior"], "almadar-std/std-retry");
        let resolved = json(&host.run("behavior/resolve", &[value]).expect("resolve"));
        assert_eq!(resolved["name"], "std-retry");
        let missing =
            from_json(serde_json::json!({ "behavior": "almadar-std/no-such-behavior" })).unwrap();
        assert!(
            host.run("behavior/source", &[missing]).is_err(),
            "control: an unknown behavior fails"
        );
    }

    #[test]
    fn a_resolved_behavior_carries_the_client_metadata_a_browser_kernel_registers_it_with() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry" })).unwrap();
        let resolved = json(&ProgramHost.run("behavior/resolve", &[value]).expect("resolve"));
        let metadata = &resolved["_metadata"];
        assert!(metadata["protocols"].as_array().is_some_and(|rows| !rows.is_empty()), "{metadata}");
        assert!(metadata.get("dispatchFacts").is_some(), "{metadata}");
        assert_eq!(
            metadata.as_object().unwrap().iter().filter(|(k, _)| ["operatorSites", "dispatchFacts", "protocols"].contains(&k.as_str())).count(),
            orbital_core::effects::runs_on::client_program_metadata(&from_json(resolved["orbitals"].clone()).unwrap()).expect("metadata").len(),
            "the same metadata the served client program carries"
        );
    }

    fn resolved_again(options: serde_json::Value) -> Value {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry" })).unwrap();
        ProgramHost.run("behavior/resolve", &[value, from_json(options).unwrap()]).expect("resolve")
    }

    fn one_orbitals_list(a: &Value, b: &Value) -> bool {
        match (a.get("orbitals"), b.get("orbitals")) {
            (Some(Value::Array(a)), Some(Value::Array(b))) => orbital_core::Shared::ptr_eq(a, b),
            other => panic!("orbitals are lists, not {other:?}"),
        }
    }

    #[test]
    fn a_behavior_resolved_again_answers_the_value_built_the_first_time() {
        let first = resolved_again(serde_json::json!({}));
        let again = resolved_again(serde_json::json!({}));
        assert!(one_orbitals_list(&first, &again), "one value of one resolved program");
    }

    #[test]
    fn control_a_behavior_resolved_with_split_pages_is_its_own_value() {
        let whole = resolved_again(serde_json::json!({}));
        let split = resolved_again(serde_json::json!({ "splitPages": true }));
        assert!(!one_orbitals_list(&whole, &split), "other compiler settings are another program");
    }

    #[test]
    fn edge_a_resolved_program_keeps_the_metadata_it_already_carries() {
        let mut program = from_json(serde_json::json!({ "name": "P", "orbitals": [], "_metadata": { "provenance": "kept" } })).unwrap();
        with_client_metadata(&mut program).expect("client metadata");
        let program = json(&program);
        assert_eq!(program["_metadata"]["provenance"], "kept");
        assert!(program["_metadata"].get("protocols").is_some());
    }

    #[test]
    fn source_with_the_file_option_answers_the_path_and_file_text_as_read_behavior_does() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry" })).unwrap();
        let file = from_json(serde_json::json!({ "file": true })).unwrap();
        let answered =
            json(&ProgramHost::source("behavior/source", Some(&value), Some(&file)).expect("file"));
        let path =
            reflect::behavior_source_path("almadar-std/std-retry")
                .unwrap();
        assert_eq!(
            answered,
            serde_json::json!({ "path": path, "source": std::fs::read_to_string(&path).unwrap() })
        );
        assert!(answered["path"]
            .as_str()
            .unwrap()
            .ends_with("std-retry.lolo"));
        let program =
            json(&ProgramHost::source("behavior/source", Some(&value), None).expect("program"));
        assert_eq!(
            program,
            json(
                &from_json(
                    reflect::source("almadar-std/std-retry").unwrap()
                )
                .unwrap()
            ),
            "control: without the option the answer stays the program"
        );
        assert!(program.get("path").is_none());
    }

    #[test]
    fn describe_answers_a_trait_without_vectors_whatever_the_options() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let value = from_json(serde_json::json!({ "behavior": "almadar-std/std-retry", "trait": "Retry" })).unwrap();
        let plain = json(&ProgramHost.run("behavior/describe", &[value.clone()]).expect("describe"));
        let knobs = plain["knobs"].as_array().unwrap();
        assert_eq!(knobs.len(), 5, "{plain}");
        assert!(knobs.iter().all(|k| k.get("vector").is_none()));
        assert_eq!(plain["model"], "");
        let options = from_json(serde_json::json!({ "emit": { "success": "DESCRIBED", "failure": "DESCRIBE_FAILED" } })).unwrap();
        assert_eq!(json(&ProgramHost.run("behavior/describe", &[value, options]).unwrap()), plain, "control: the emit options do not change the answer");
    }

    #[test]
    fn catalog_lists_rows_with_no_vectors() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let scope = from_json(serde_json::json!({ "paths": ["almadar-std/ml/organisms"] })).unwrap();
        let bare = json(&ProgramHost::catalog(Some(&scope), None).expect("catalog"));
        let entries = bare.as_array().unwrap();
        assert!(!entries.is_empty());
        assert!(entries.iter().all(|e| e["vectors"] == serde_json::json!({}) && e["model"] == "" && e["traits"].is_array()));
        let keys: Vec<&str> = entries.iter().map(|e| e["behavior"].as_str().unwrap()).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "rows come in `<prefix>/<name>` order: {keys:?}");

        let lean = from_json(serde_json::json!({ "traits": false })).unwrap();
        let lean = json(&ProgramHost::catalog(Some(&scope), Some(&lean)).unwrap());
        assert!(lean.as_array().unwrap().iter().all(|e| e.get("traits").is_none()));

        let none = from_json(serde_json::json!({ "exposure": [] })).unwrap();
        assert!(ProgramHost::catalog(Some(&none), None).is_err(), "control: no paths fails");
        let bad = from_json(serde_json::json!({ "paths": ["almadar-std/ml/organisms"], "exposure": ["nope"] })).unwrap();
        assert!(ProgramHost::catalog(Some(&bad), None).is_err(), "control: an unknown exposure fails");
    }

    #[test]
    fn a_catalog_row_carries_the_path_a_uses_line_imports_it_by() {
        let scope = from_json(serde_json::json!({ "paths": ["almadar-std/dev/atoms"] })).unwrap();
        let lean = from_json(serde_json::json!({ "traits": false })).unwrap();
        let rows = json(&ProgramHost::catalog(Some(&scope), Some(&lean)).unwrap());
        let rows = rows.as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let key = row["behavior"].as_str().unwrap();
            let name = key.strip_prefix("almadar-std/").expect("a std row");
            assert_eq!(row["importPath"], format!("std/behaviors/{name}"), "row {key}");
        }
    }

    #[test]
    fn a_listing_without_traits_reads_the_same_rows_from_headers_as_from_programs() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let scope = from_json(serde_json::json!({ "paths": ["almadar-std/ml/organisms", "almadar-std/dev/atoms"] })).unwrap();
        let header = json(&ProgramHost::catalog(Some(&scope), Some(&from_json(serde_json::json!({ "traits": false })).unwrap())).unwrap());
        let program = json(&ProgramHost::catalog(Some(&scope), None).unwrap());
        let facts = |rows: &serde_json::Value| -> Vec<serde_json::Value> {
            rows.as_array().unwrap().iter().map(|e| serde_json::json!([e["behavior"], e["package"], e["topic"], e["level"], e["exposure"], e["description"], e["capabilities"], e["pattern"]])).collect()
        };
        assert!(!facts(&header).is_empty());
        assert_eq!(facts(&header), facts(&program), "header rows and program rows agree on every path and header fact");
    }

    #[test]
    fn control_a_header_row_never_lowers_its_program() {
        let dir = tempfile::tempdir().unwrap();
        let lolo = dir.path().join("broken-body.lolo");
        std::fs::write(&lolo, "app broken-body [\n  version: \"1.0.0\",\n  description: \"Listed from its header.\"\n]\norbital BrokenBody {\n  this body does not parse\n}\n").unwrap();
        let text = std::fs::read_to_string(&lolo).unwrap();
        let header = orbital_lolo::parse_app_header(&text).expect("the header parses although the body does not");
        assert_eq!(header.description.as_deref(), Some("Listed from its header."));
        assert!(orbital_lolo::parse_str(&text).is_err(), "control: the whole program does not parse");
    }

    #[test]
    fn behavior_texts_is_not_an_operator_the_host_answers() {
        let scope = from_json(serde_json::json!({ "paths": ["almadar-std/ml/organisms"] })).unwrap();
        let unknown = ProgramHost.run("behavior/texts", &[scope]).unwrap_err();
        assert!(unknown.message.contains("behavior/texts"), "{}", unknown.message);
    }

    #[test]
    fn packages_lists_each_installed_package_with_its_resolved_vectors() {
        let listed = json(&ProgramHost::packages().expect("packages"));
        let cwd = std::env::current_dir().unwrap();
        let installed = discover_packages(&cwd).unwrap();
        let entries = listed.as_array().unwrap();
        assert_eq!(entries.len(), installed.len());
        assert!(!entries.is_empty());
        for (entry, pkg) in entries.iter().zip(&installed) {
            assert_eq!(entry["prefix"], pkg.prefix.as_str());
            assert_eq!(entry["root"], pkg.root.to_string_lossy().as_ref());
            let vectors = resolve_vectors(
                pkg,
                &UreqFetcher,
            )
            .unwrap();
            match vectors {
                Some(path) => {
                    assert_eq!(entry["vectors"], path.to_string_lossy().as_ref());
                    let kind = entry["vectorsIn"].as_str().unwrap();
                    assert!(["node-modules", "sidecars", "outside"].contains(&kind));
                    assert_eq!(entry["vectorsRel"].is_null(), kind == "outside");
                }
                None => assert!(
                    entry["vectors"].is_null() && entry["vectorsRel"].is_null() && entry["vectorsIn"].is_null(),
                    "control: no orb.vectors is null"
                ),
            }
        }
        assert!(entries.iter().any(|e| e["prefix"] == "almadar-std"));
    }

    /// A core providing language 1.0.0 in `node_modules`: discovery reads only its language version.
    fn write_core(node_modules: &Path) {
        let dir = node_modules.join("@almadar/core");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({ "name": "@almadar/core", "version": "10.1.0", "orbLanguage": { "version": "1.7.0" } });
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    }

    fn write_package(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir.join("behaviors/registry")).unwrap();
        std::fs::write(dir.join("behaviors/registry/pa-x.orb"), "{}").unwrap();
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("dist/vectors.vec"), "x").unwrap();
        let manifest = serde_json::json!({
            "name": name, "version": "1.0.0",
            "orb": { "prefix": "pa", "registry": "behaviors/registry", "vectors": "dist/vectors.vec", "language": "^1" },
        });
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn packages_answer_each_snapshot_relative_to_a_fixed_anchor() {
        use orbital_core::behavior_packages::discover_with_cache;
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let cache = tmp.path().join("cache");
        let installed = tmp.path().join("node_modules/@fake/pkg-a");
        write_core(&tmp.path().join("node_modules"));
        write_package(&installed, "@fake/pkg-a");
        let found = discover_with_cache(tmp.path(), &store, &cache).unwrap();
        let vectors = found[0].vectors.clone().unwrap();
        let place = vectors_place(&vectors, tmp.path(), &cache);
        assert_eq!((place.kind, place.rel.as_deref()), ("node-modules", Some("@fake/pkg-a/dist/vectors.vec")));

        let below = tmp.path().join("deeper");
        std::fs::create_dir_all(&below).unwrap();
        let higher = vectors_place(&vectors, &below, &cache);
        assert_eq!((higher.kind, higher.rel), ("outside", None), "control: a node_modules higher up the ancestors");

        let elsewhere = vectors_place(Path::new("/nowhere/orb.vectors"), tmp.path(), &cache);
        assert_eq!((elsewhere.kind, elsewhere.rel), ("outside", None), "control: no anchor holds it");
    }

    #[test]
    fn the_default_sidecar_store_is_an_anchor_and_a_custom_cache_is_outside() {
        let home = std::env::var_os("HOME").map(PathBuf::from).expect("HOME");
        let store = home.join(".almadar/sidecars");
        let cached = vectors_place(&store.join("abc123"), Path::new("/nowhere"), &store);
        assert_eq!((cached.kind, cached.rel.as_deref()), ("sidecars", Some("abc123")));
        let tmp = tempfile::tempdir().unwrap();
        let custom = vectors_place(&tmp.path().join("abc123"), Path::new("/nowhere"), tmp.path());
        assert_eq!((custom.kind, custom.rel), ("outside", None), "control: a cache that is not the default");
    }

    #[test]
    fn a_linked_package_whose_real_path_is_outside_the_anchor_is_outside() {
        use orbital_core::behavior_packages::discover_with_cache;
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("workspace/pkg-b");
        write_package(&real, "pkg-b");
        std::fs::create_dir_all(tmp.path().join("node_modules")).unwrap();
        write_core(&tmp.path().join("node_modules"));
        std::os::unix::fs::symlink(&real, tmp.path().join("node_modules/pkg-b")).unwrap();
        let found = discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("cache")).unwrap();
        let place = vectors_place(found[0].vectors.as_deref().unwrap(), tmp.path(), &tmp.path().join("cache"));
        assert_eq!((place.kind, place.rel), ("outside", None));
    }

    #[test]
    fn program_compose_keeps_the_lazy_programs_its_programs_carry() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let late = serde_json::json!({ "name": "Late", "orbitals": [] });
        let compose = |programs: Vec<serde_json::Value>| {
            let list = programs.into_iter().map(|p| from_json(p).unwrap()).collect::<Vec<_>>();
            let options = from_json(serde_json::json!({ "appName": "App" })).unwrap();
            host.run("program/compose", &[Value::Array(list.into()), options]).map(|v| json(&v))
        };
        let drop = |lazy: Option<serde_json::Value>| {
            let mut program = serde_json::json!({ "name": "Drop", "orbitals": [{ "behavior": "almadar-std/std-file-drop", "orbital": "FileDropOrbital" }] });
            if let Some(lazy) = lazy {
                program["lazyPrograms"] = lazy;
            }
            program
        };
        let kept = compose(vec![drop(Some(serde_json::json!({ "lazy/Late.orb": late.clone() })))]).expect("compose");
        assert_eq!(kept["lazyPrograms"], serde_json::json!({ "lazy/Late.orb": late }), "{kept}");
        let none = compose(vec![drop(None)]).expect("compose");
        assert!(none.get("lazyPrograms").is_none(), "control: nothing carried, nothing added: {none}");
        let clash = compose(vec![
            drop(Some(serde_json::json!({ "lazy/Late.orb": late.clone() }))),
            drop(Some(serde_json::json!({ "lazy/Late.orb": { "name": "Other", "orbitals": [] } }))),
        ]);
        assert!(clash.is_err_and(|e| e.message.contains("lazy/Late.orb")), "edge: two programs carrying different programs for one file are refused");
    }

    #[test]
    fn program_compose_keeps_the_lazy_source_its_program_names() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let compose = |sources: Vec<Option<&str>>| {
            let list = sources
                .into_iter()
                .map(|behavior| {
                    let mut program = serde_json::json!({ "name": "Drop", "orbitals": [{ "behavior": "almadar-std/std-file-drop", "orbital": "FileDropOrbital" }] });
                    if let Some(behavior) = behavior {
                        program["lazySource"] = serde_json::json!({ "behavior": behavior });
                    }
                    from_json(program).unwrap()
                })
                .collect::<Vec<_>>();
            let options = from_json(serde_json::json!({ "appName": "App" })).unwrap();
            host.run("program/compose", &[Value::Array(list.into()), options]).map(|v| json(&v))
        };
        let kept = compose(vec![Some("pkg/site")]).expect("compose");
        assert_eq!(kept["lazySource"], serde_json::json!({ "behavior": "pkg/site" }), "{kept}");
        assert!(compose(vec![None]).expect("compose").get("lazySource").is_none(), "control: none named, none added");
        let clash = compose(vec![Some("pkg/site"), Some("pkg/other")]);
        assert!(clash.is_err_and(|e| e.message.contains("lazySource")), "edge: two programs naming different lazy sources are refused");
    }

    #[test]
    fn program_compose_assembles_an_orbital_value_into_an_app_carrying_its_hooks() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "Drop", "orbitals": [{ "behavior": "almadar-std/std-file-drop", "orbital": "FileDropOrbital" }] })).unwrap();
        let options =
            from_json(serde_json::json!({ "appName": "DropApp", "theme": "ocean" })).unwrap();
        let schema = json(
            &host
                .run(
                    "program/compose",
                    &[Value::Array(vec![program.clone()].into()), options],
                )
                .expect("compose"),
        );
        assert_eq!(schema["name"], "DropApp");
        assert_eq!(schema["theme"], "ocean");
        assert_eq!(
            schema["inbound"],
            serde_json::json!(["file-drop"]),
            "the imported behavior's hook joins the app"
        );
        assert_eq!(
            schema["orbitals"][0]["reference"]["ref"],
            "Source.orbitals.FileDropOrbital"
        );
        let bad = from_json(serde_json::json!({ "appName": "X", "layout": "grid" })).unwrap();
        assert!(
            host.run("program/compose", &[Value::Array(vec![program].into()), bad])
                .unwrap_err()
                .message
                .contains("layout must be one of"),
            "control: an unknown layout is refused"
        );
    }

    #[test]
    fn program_compose_runs_exactly_the_options_the_operator_table_declares() {
        use orbital_core::language::registry::{get_operator, OperatorTypeRef, OperatorTypeRefKind};
        let options = &get_operator("program/compose").expect("table entry").params[1].ty;
        let OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) = options else {
            panic!("program/compose options are an object");
        };
        let mut declared: Vec<&str> = fields.keys().map(String::as_str).collect();
        declared.sort_unstable();
        let mut run = COMPOSE_OPTION_KEYS.to_vec();
        run.sort_unstable();
        assert_eq!(declared, run);
        let bad = from_json(serde_json::json!({ "appName": "X", "bogus": "y" })).unwrap();
        let refused = ProgramHost.run("program/compose", &[Value::Array(Vec::new().into()), bad]).unwrap_err();
        assert!(refused.message.contains("unsupported option \"bogus\""), "control: {}", refused.message);
    }

    #[test]
    fn eval_writes_a_valid_program_into_the_project_and_refuses_an_invalid_one() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = json(
            &host
                .run("program/read", &[Value::String(NOTE.to_string().into())])
                .unwrap(),
        );
        let project = std::env::temp_dir().join(format!("orb-eval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let out = json(
            &host
                .eval_in(&project, program.clone(), None)
                .expect("a valid program evaluates"),
        );
        assert_eq!(out["behavior"], "./orbitals/note-pad");
        assert_eq!(
            out["traits"],
            serde_json::json!([{ "behavior": "./orbitals/note-pad", "trait": "NoteView" }])
        );
        assert!(
            project.join("orbitals/note-pad.orb").is_file(),
            "the program is written into the project"
        );
        let mut broken = program.clone();
        broken["orbitals"][0]["traits"][0]["stateMachine"]["states"] = serde_json::json!([]);
        let refused = host.eval_in(&project, broken, None).unwrap_err();
        assert!(
            refused.message.starts_with("program/eval: ") && !refused.errors.is_empty(),
            "control: an invalid program is refused with its findings: {}",
            refused.message
        );
    }

    const PAGE_CLIENT_PAIR: &str = r#"app page-client-pair [
  version: "1.0.0",
  description: "Two browser-run traits on one route page."
]

orbital PairOrbital {
  entity Pair [runtime] {
    id : string!
    clip : string = ""
  }

  trait Picker -> Pair [client] {
    initial: idle

    state idle {
      INIT -> idle
      GO -> idle
        (emit PICKED { value: @payload.value })
    }

    emits {
      PICKED -> external {
        value : string!
      }
    }

    listens {
      GO {
        value : string!
      }
    }
  }

  trait Board -> Pair [client] {
    initial: ready

    state ready {
      INIT -> ready
      CHOSEN -> ready
        (set @entity.clip @payload.clip)
        (emit BUILT { clip: @entity.clip })
    }

    emits {
      BUILT -> external {
        clip : string!
      }
    }

    listens {
      Picker.PICKED -> CHOSEN with { clip: ?value }
      CHOSEN {
        clip : string!
      }
    }
  }

  page "/play" -> Picker, Board
}
"#;

    #[test]
    fn a_step_replay_delivers_between_the_browser_run_traits_of_a_route_page() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| {
            crate::lower_lolo_file(path, loader.reads())
        });
        let host = ProgramHost;
        let program = host
            .run(
                "program/read",
                &[Value::String(PAGE_CLIENT_PAIR.to_string().into())],
            )
            .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "PairOrbital", "trait": "Picker", "from": "idle", "event": "GO", "payload": { "value": "walk" } }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        let moved: Vec<(String, String)> = played[0]["result"]["outcomes"]
            .as_array()
            .expect("outcomes")
            .iter()
            .map(|o| {
                (
                    o["trait"].as_str().unwrap_or("").to_string(),
                    o["event"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert!(
            moved.contains(&("Board".to_string(), "CHOSEN".to_string())),
            "no browser runs a replay's [client] traits, so it delivers to them itself: {moved:?}"
        );
        assert!(
            moved.contains(&("Picker".to_string(), "GO".to_string())),
            "control: the requested trait still runs first: {moved:?}"
        );
    }

    #[test]
    fn step_accepts_a_tick_in_place_of_an_event_and_refuses_both_or_neither() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = host.run("program/read", &[Value::String(NOTE.to_string().into())]).unwrap();
        let refused = |request: serde_json::Value| {
            host.run("program/step", &[program.clone(), from_json(serde_json::json!([request])).unwrap()]).unwrap_err().message
        };
        let both = refused(serde_json::json!({ "orbital": "NoteOrbital", "trait": "NoteView", "from": "idle", "event": "INIT", "tick": "bump" }));
        assert!(both.contains("an event or a tick, not both"), "{both}");
        let neither = refused(serde_json::json!({ "orbital": "NoteOrbital", "trait": "NoteView", "from": "idle" }));
        assert!(neither.contains("needs an event or a tick"), "{neither}");
        let unknown = refused(serde_json::json!({ "orbital": "NoteOrbital", "trait": "NoteView", "from": "idle", "tick": "nope" }));
        assert!(!unknown.contains("needs"), "a tick request passes validation and the kernel names the unknown tick: {unknown}");
    }

    #[test]
    fn step_plays_a_transition_and_dependencies_list_what_the_program_imports() {
        orbital_compiler::loader::register_source_lowerer(|path, loader, _| crate::lower_lolo_file(path, loader.reads()));
        let host = ProgramHost;
        let program = host
            .run("program/read", &[Value::String(NOTE.to_string().into())])
            .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "NoteOrbital", "trait": "NoteView", "from": "idle", "event": "INIT", "payload": {} }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program.clone(), requests])
                .expect("steps"),
        );
        assert_eq!(played[0]["result"]["transitionFired"], true);
        assert_eq!(
            played[0]["result"]["state"],
            serde_json::json!({ "before": "idle", "after": "idle" })
        );
        let bad = from_json(serde_json::json!([{ "trait": "NoteView" }])).unwrap();
        assert!(
            host.run("program/step", &[program, bad])
                .unwrap_err()
                .message
                .contains("needs a orbital"),
            "control: a request without its orbital is refused"
        );
        let importer = from_json(serde_json::json!({ "name": "Uses", "orbitals": [{ "name": "R", "uses": [{ "from": "std/behaviors/std-retry", "as": "Retry" }], "traits": [], "pages": [] }] })).unwrap();
        let graph = json(
            &host
                .run("behavior/dependencies", &[importer])
                .expect("graph"),
        );
        assert_eq!(graph["orbitals"]["R"], serde_json::json!(["std-retry"]));
        assert_eq!(graph["behaviors"]["std-retry"]["layer"], "std");
        let alone = from_json(serde_json::json!({ "name": "Alone", "orbitals": [{ "name": "A", "traits": [], "pages": [] }] })).unwrap();
        let graph = json(&host.run("behavior/dependencies", &[alone]).expect("graph"));
        assert_eq!(
            graph,
            serde_json::json!({ "orbitals": { "A": [] }, "behaviors": {} }),
            "control: a program with no uses lists none"
        );
    }

    #[test]
    fn step_reports_each_ensures_judged_by_the_kernel_and_whether_a_failure_was_routed() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "CounterApp", "orbitals": [{ "name": "Counting",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
            "pages": [],
            "traits": [{ "name": "Count", "linkedEntity": "Counter", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "INC",
                      "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]],
                      "ensures": [["=", "@entity.count", ["+", "@fromEntity.count", 1]], ["=", "@entity.count", 99]] },
                    { "from": "ready", "to": "ready", "event": "GATED", "guard": ["=", 1, 2],
                      "ensures": [["=", "@entity.count", 0]] }
                ] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([
            { "orbital": "Counting", "trait": "Count", "from": "ready", "event": "INC", "payload": {} },
            { "orbital": "Counting", "trait": "Count", "from": "ready", "event": "GATED", "payload": {} }
        ]))
        .unwrap();
        let played = json(
            &host
                .run("program/step", &[program.clone(), requests.clone()])
                .expect("steps"),
        );
        let inc = &played[0]["result"];
        assert_eq!(
            inc["effects"][0]["routed"], false,
            "an executed set routes nothing"
        );
        assert_eq!(inc["pendingAsks"], serde_json::json!([]), "no ask left pending: {inc}");
        assert_eq!(inc["ensures"][0]["verdict"], "held", "{inc}");
        assert_eq!(inc["ensures"][1]["verdict"], "broken");
        assert_eq!(
            inc["ensures"][1]["proposition"],
            serde_json::json!(["=", "@entity.count", 99])
        );
        assert_eq!(inc["ensures"][1]["counterexample"]["entity"]["count"], 1);
        assert_eq!(
            inc["ensures"][1]["counterexample"]["fromEntity"]["count"],
            0
        );
        let gated = &played[1]["result"];
        assert_eq!(gated["transitionFired"], false);
        assert_eq!(gated["ensures"][0]["verdict"], "inconclusive", "{gated}");
        assert_eq!(gated["ensures"][0]["reason"], "the transition did not fire");
        assert!(
            orbital_core::json_value::from_json_value::<orbital_core::program_machine::PlayedStep>(&played[0])
                .is_ok(),
            "the host answers the typed PlayedStep wire"
        );
        assert!(
            inc.get("rendered").is_none(),
            "control: no render facts unless options.render asks"
        );
        let bad = host
            .run(
                "program/step",
                &[
                    program,
                    requests,
                    from_json(serde_json::json!({ "render": "yes" })).unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            bad.message.contains("options.render must be a boolean"),
            "{}",
            bad.message
        );
    }

    #[test]
    fn the_render_probe_resolves_the_program_with_the_steps_config_knobs() {
        let scratch = Scratch::new("almadar-step-config").unwrap();
        let program = serde_json::json!({ "name": "KnobApp", "typeContractVersion": 1, "orbitals": [{ "name": "Knobs",
            "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "pages": [],
            "traits": [{ "name": "K", "linkedEntity": "Box", "config": { "limit": { "type": "number", "default": 1 } },
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "GO", "effects": [["set", "@entity.n", "@config.limit"]] }] } }] }] });
        let path = scratch.write("program.orb", &program.to_string()).unwrap();
        let effect = |steps: serde_json::Value| {
            let schema = resolve_with_step_config(&path, steps.as_array().unwrap()).unwrap();
            serde_json::to_value(&schema).unwrap()["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"].to_string()
        };
        let seeded = effect(serde_json::json!([{ "trait": "K", "config": { "limit": 7 } }]));
        let default = effect(serde_json::json!([{ "trait": "K" }]));
        assert!(seeded.contains('7') && !default.contains('7'), "{seeded} vs {default}");
        assert!(
            resolve_with_step_config(&path, &[serde_json::json!({ "trait": "K", "config": { "nope": 1 } })]).is_err(),
            "edge: an undeclared knob is refused"
        );
    }

    #[test]
    fn a_memory_store_replay_sends_no_row_ask_to_a_declared_driver_and_refuses_what_it_cannot_honor() {
        let mut schema: orbital_core::OrbitalSchema = orbital_core::json_value::from_json_value(&serde_json::json!({
            "name": "shop", "store": "Rows", "orbitals": [{ "name": "Shop",
                "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows", "fields": [] },
                "auxiliaryEntities": [{ "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows", "fields": [] }],
                "traits": [] }] }))
        .unwrap();
        without_store_drivers(&mut schema);
        let value = serde_json::to_value(&schema).unwrap();
        assert!(value.get("store").is_none(), "{value}");
        assert!(value["orbitals"][0]["entity"].get("store").is_none(), "{value}");
        assert!(value["orbitals"][0]["auxiliaryEntities"][0].get("store").is_none(), "{value}");

        let child = |store: bool, nested: Vec<orbital_compiler::phases::lazy::ResolvedLazy>| {
            let entity = if store { serde_json::json!({ "name": "Ticket", "persistence": "persistent", "store": "Rows", "fields": [] }) } else { serde_json::json!({ "name": "Ticket", "persistence": "runtime", "fields": [] }) };
            orbital_compiler::phases::lazy::ResolvedLazy {
                orbital: "Late".into(),
                orb_ref: "lazy/Late.orb".into(),
                schema: orbital_core::json_value::from_json_value(&serde_json::json!({ "name": "Late", "store": "Rows", "orbitals": [{ "name": "Late", "entity": entity, "traits": [] }] })).unwrap(),
                lazy: nested,
                cache_key: None,
            }
        };
        let mut lazy = vec![child(true, vec![child(true, Vec::new())])];
        lazy_without_store_drivers(&mut lazy);
        for page in [&lazy[0], &lazy[0].lazy[0]] {
            let value = serde_json::to_value(&page.schema).unwrap();
            assert!(value.get("store").is_none() && value["orbitals"][0]["entity"].get("store").is_none(), "a lazy child of a memory replay keeps no store driver: {value}");
        }

        let program = from_json(serde_json::json!({ "name": "CounterApp", "orbitals": [{ "name": "Counting",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "Count", "linkedEntity": "Counter", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "transitions": [{ "from": "ready", "to": "ready", "event": "INC", "effects": [] }] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Counting", "trait": "Count", "from": "ready", "event": "INC", "payload": {} }])).unwrap();
        let run = |options: serde_json::Value| ProgramHost.run("program/step", &[program.clone(), requests.clone(), from_json(options).unwrap()]);
        assert!(run(serde_json::json!({ "store": "disk" })).unwrap_err().message.contains("options.store must be \"memory\""));
        assert!(run(serde_json::json!({ "store": "memory", "live": true })).unwrap_err().message.contains("a live run uses the program's own store"));
        assert!(run(serde_json::json!({ "store": "memory" })).is_ok(), "control: a replay keeps its rows in memory");
    }

    #[test]
    fn a_step_named_with_its_source_resolves_with_the_locales_catalog_beside_it() {
        let scratch = Scratch::new("almadar-step-source").unwrap();
        let text = "app tiny [\n  version: \"1.0.0\",\n  description: \"x\",\n  locales: [sl, en]\n]\norbital O {\n  entity E [runtime] {\n    id : string!\n  }\n  trait T -> E {\n    initial: idle\n    state idle {\n      INIT -> idle\n        (render-ui main { type: stack, title: (i18n/t \"greeting\") })\n    }\n  }\n  page \"/\" -> T\n}\n";
        let source = scratch.write("tiny.lolo", text).unwrap();
        for locale in ["sl", "en"] {
            std::fs::create_dir_all(source.parent().unwrap().join("locales").join(locale)).unwrap();
        }
        scratch.write("locales/sl/tiny.json", r#"{"greeting":"Pozdravljeni"}"#).unwrap();
        scratch.write("locales/en/tiny.json", r#"{"greeting":"Hello"}"#).unwrap();
        let program = json(&ProgramHost.run("program/read", &[Value::string(text), from_json(serde_json::json!({})).unwrap()]).expect("reads"));
        let elsewhere = Scratch::new("almadar-step-copy").unwrap();
        let copy = elsewhere.write("program.orb", &program.to_string()).unwrap();
        let messages = |at: &Path| serde_json::to_value(resolve_with_step_config_at(&copy, at, &[]).unwrap()).unwrap()["messages"].clone();
        assert_eq!(messages(&source)["sl"]["tiny:greeting"], serde_json::json!("Pozdravljeni"));
        assert_eq!(messages(&copy)["sl"]["tiny:greeting"], serde_json::Value::Null, "control: the copy has no catalog beside it");
    }

    #[test]
    fn a_replay_copy_reads_an_imported_behaviors_catalog_where_the_copy_measured_it_and_its_own_beside_the_source() {
        let scratch = Scratch::new("almadar-replay-catalogs").unwrap();
        let root = scratch.write("keep", "").unwrap().parent().unwrap().to_path_buf();
        for dir in ["copy", "src/a", "dep/locales/en", "src/a/locales/en"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("dep/locales/en/dep.json"), r#"{"all":"All"}"#).unwrap();
        std::fs::write(root.join("src/a/locales/en/tiny.json"), r#"{"hello":"Hi"}"#).unwrap();
        let mut resolved: orbital_core::OrbitalSchema = orbital_core::json_value::from_json_value(&serde_json::json!({
            "name": "tiny", "locales": ["en"], "orbitals": [],
            "_metadata": { "messageSources": { "tiny": ".", "dep": "../dep" } }
        }))
        .unwrap();
        let catalogs = replay_catalogs(&mut resolved, &root.join("copy/program.orb"), &root.join("src/a/tiny.lolo"), &orbital_core::read_set::ReadRecorder::new()).unwrap();
        assert_eq!(catalogs["en"]["dep:all"], "All", "the imported behavior's catalog: {catalogs:?}");
        assert_eq!(catalogs["en"]["tiny:hello"], "Hi", "control: the program's own catalog still comes from beside the source: {catalogs:?}");
        assert!(!catalogs["en"].contains_key("dep:missing"), "control: nothing is invented");
    }

    #[test]
    fn step_refuses_render_props_that_is_not_a_boolean_or_has_no_render_facts_to_extend() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "CounterApp", "orbitals": [{ "name": "Counting",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "Count", "linkedEntity": "Counter", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "transitions": [{ "from": "ready", "to": "ready", "event": "INC", "effects": [] }] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([
            { "orbital": "Counting", "trait": "Count", "from": "ready", "event": "INC", "payload": {} }
        ]))
        .unwrap();
        let run = |options: serde_json::Value| {
            host.run("program/step", &[program.clone(), requests.clone(), from_json(options).unwrap()])
        };
        assert!(run(serde_json::json!({ "renderProps": "yes", "render": true }))
            .unwrap_err()
            .message
            .contains("options.renderProps must be a boolean"));
        assert!(run(serde_json::json!({ "renderProps": true }))
            .unwrap_err()
            .message
            .contains("needs options.render: true"));
        assert!(
            run(serde_json::json!({ "renderProps": false })).is_ok(),
            "control: renderProps false asks nothing extra"
        );
    }

    #[test]
    fn step_seeds_the_entity_and_pins_now_for_that_request_only() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "GateApp", "orbitals": [{ "name": "Gating",
            "entity": { "name": "Gate", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string", "default": "" }] },
            "pages": [],
            "traits": [{ "name": "G", "linkedEntity": "Gate", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }, { "name": "open" }],
                "transitions": [
                    { "from": "ready", "to": "open", "event": "OPEN", "guard": ["=", "@entity.owner", "ann"] },
                    { "from": "ready", "to": "open", "event": "LATE", "guard": ["time/isAfter", "@now", "1970-01-01T00:00:01.000Z"] }
                ] } }] }] }))
        .unwrap();
        let step = |extra: serde_json::Value| {
            let mut r = serde_json::json!({ "orbital": "Gating", "trait": "G", "from": "ready", "payload": {} });
            r.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            r
        };
        let requests = from_json(serde_json::json!([
            step(serde_json::json!({ "event": "OPEN", "entity": { "owner": "ann" } })),
            step(serde_json::json!({ "event": "OPEN", "entity": { "owner": "bob" } })),
            step(serde_json::json!({ "event": "LATE", "now": 0 })),
            step(serde_json::json!({ "event": "LATE" }))
        ]))
        .unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        assert_eq!(
            played[0]["result"]["guard"], "pass",
            "a seeded owner admits the guard: {}",
            played[0]
        );
        assert_eq!(
            played[1]["result"]["guard"], "fail",
            "control: another owner does not"
        );
        assert_eq!(
            played[2]["result"]["guard"], "fail",
            "a pinned @now of 0 is not past one second after the epoch: {}",
            played[2]
        );
        assert_eq!(
            played[3]["result"]["guard"], "pass",
            "control: the real clock is"
        );
        assert_eq!(
            played[0]["entity"],
            serde_json::json!({ "owner": "ann" }),
            "the request is answered as asked"
        );
    }

    #[test]
    fn step_reports_each_cascaded_arm_with_its_own_effects() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "RelayApp",
            "osGrants": { "fs": [], "exec": [], "net": [], "env": ["HOME"], "stdio": [], "sys": [], "desktop": [] },
            "orbitals": [{ "name": "Auth",
            "entity": { "name": "Key", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [
                { "name": "ApiKeys", "linkedEntity": "Key", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "ISSUE", "effects": [["emit", "ISSUED", {}]] }] } },
                { "name": "ServerBearer", "linkedEntity": "Key",
                  "listens": [{ "event": "ISSUED", "triggers": "ARM", "source": { "kind": "trait", "trait": "ApiKeys" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                    "transitions": [
                        { "from": "idle", "to": "armed", "event": "ARM", "effects": [["os/getenv", "HOME", { "key": "home", "emit": { "success": "GOT", "failure": "NOGO" } }]] },
                        { "from": "armed", "to": "armed", "event": "GOT" }, { "from": "armed", "to": "idle", "event": "NOGO" }
                    ] } }
            ] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Auth", "trait": "ApiKeys", "from": "idle", "event": "ISSUE", "payload": {} }])).unwrap();
        let played = json(&host.run("program/step", &[program, requests]).expect("steps"));
        let r = &played[0]["result"];
        assert_eq!(r["outcomes"][1]["effects"][0]["type"], "os/getenv", "the cascaded arm reports its own effect: {r}");
        assert_eq!(r["outcomes"][0]["effects"], r["effects"], "control: the requested trait's entry carries the top-level effects");
        assert_eq!(r["effects"].as_array().map(Vec::len), Some(1), "the top-level effects stay the requested arm's only: {r}");
    }

    fn client_reach_program() -> Value {
        from_json(serde_json::json!({ "name": "Reach", "orbitals": [{ "name": "Ui",
            "entity": { "name": "Obj", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string" }] },
            "traits": [
                { "name": "Panel", "linkedEntity": "Obj", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": "Go", "action": "GO" }]] },
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.went", "go"]] }] } },
                { "name": "Signer", "linkedEntity": "Obj", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SIGN", "effects": [["set", "@entity.went", "signed"]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Panel" }] }, { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }] }]
        }] }))
        .unwrap()
    }

    // G-CROSS-959: `orb verify-walk --client` plays each row as an outside client through program/step.
    #[test]
    fn a_step_request_played_as_a_client_is_refused_an_event_no_client_can_send() {
        let requests = from_json(serde_json::json!([{ "orbital": "Ui", "trait": "Signer", "from": "idle", "event": "SIGN", "payload": {}, "client": true }])).unwrap();
        let played = json(&ProgramHost.run("program/step", &[client_reach_program(), requests]).expect("steps"));
        let r = &played[0]["result"];
        assert_eq!(r["transitionFired"], false, "{r}");
        assert!(r["failure"].as_str().is_some_and(|f| f.starts_with("not-client-sendable: ")), "{r}");
    }

    #[test]
    fn control_a_step_request_played_as_a_client_plays_a_control_event() {
        let requests = from_json(serde_json::json!([{ "orbital": "Ui", "trait": "Panel", "from": "idle", "event": "GO", "payload": {}, "client": true }])).unwrap();
        let played = json(&ProgramHost.run("program/step", &[client_reach_program(), requests]).expect("steps"));
        assert_eq!(played[0]["result"]["transitionFired"], true, "{played}");
    }

    #[test]
    fn step_lists_every_trait_the_dispatch_cascade_moved_in_order() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "RelayApp", "orbitals": [{ "name": "Auth",
            "entity": { "name": "Key", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [
                { "name": "ApiKeys", "linkedEntity": "Key", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "ISSUE", "effects": [["emit", "ISSUED", {}]] }] } },
                { "name": "ServerBearer", "linkedEntity": "Key",
                  "listens": [{ "event": "ISSUED", "triggers": "ARM", "source": { "kind": "trait", "trait": "ApiKeys" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                    "transitions": [{ "from": "idle", "to": "armed", "event": "ARM" }] } }
            ] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Auth", "trait": "ApiKeys", "from": "idle", "event": "ISSUE", "payload": {} }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        let outcomes = &played[0]["result"]["outcomes"];
        assert_eq!(outcomes.as_array().map(Vec::len), Some(2), "{outcomes}");
        assert_eq!(outcomes[0]["orbital"], "Auth");
        assert_eq!(outcomes[0]["trait"], "ApiKeys");
        assert_eq!(outcomes[0]["emitted"][0]["type"], "ISSUED");
        assert_eq!(outcomes[0]["event"], "ISSUE");
        assert_eq!(outcomes[0]["arm"], 0);
        assert_eq!(outcomes[1]["trait"], "ServerBearer");
        assert_eq!(
            outcomes[1]["event"], "ARM",
            "the listener's own event: {outcomes}"
        );
        assert_eq!(outcomes[1]["fired"], true);
        assert_eq!(outcomes[1]["arm"], 0);
        assert_eq!(
            (&outcomes[1]["from"], &outcomes[1]["to"]),
            (&serde_json::json!("idle"), &serde_json::json!("armed"))
        );
    }

    #[test]
    fn control_a_single_trait_step_has_one_outcome_equal_to_its_top_level_fields() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "EditorApp", "orbitals": [{ "name": "Editor",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "Modes", "linkedEntity": "Doc", "stateMachine": {
                "states": [{ "name": "NORMAL", "isInitial": true }, { "name": "INSERT" }],
                "transitions": [{ "from": "NORMAL", "to": "INSERT", "event": "KEY", "guard": ["=", "@payload.key", "i"] }] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Editor", "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "i" } }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        let r = &played[0]["result"];
        assert_eq!(
            r["outcomes"],
            serde_json::json!([{ "orbital": "Editor", "trait": r["trait"], "event": r["event"], "from": r["state"]["before"], "to": r["state"]["after"], "arm": r["firedArm"], "fired": r["transitionFired"], "effects": r["effects"], "emitted": r["emitted"] }])
        );
    }

    #[test]
    fn step_carries_an_array_of_objects_and_bytes_to_the_next_request() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "CarryApp", "orbitals": [{ "name": "Carry",
            "entity": { "name": "Box", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 },
                { "name": "body", "type": "bytes" },
                { "name": "items", "type": "array", "default": [], "items": { "type": "object", "properties": { "name": { "name": "name", "type": "string" } } } }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "Box", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "PUT", "effects": [
                        ["set", "@entity.items", ["array/append", "@entity.items", { "name": "x" }]],
                        ["set", "@entity.body", ["bytes/from-string", "hi"]],
                        ["set", "@entity.n", 1]] },
                    { "from": "idle", "to": "done", "event": "HAS_ITEM", "guard": [">", ["array/len", "@entity.items"], 0] },
                    { "from": "idle", "to": "done", "event": "HAS_BODY", "guard": ["=", ["bytes/to-string", "@entity.body"], "hi"] },
                    { "from": "idle", "to": "done", "event": "HAS_N", "guard": ["=", "@entity.n", 1] }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str| serde_json::json!({ "orbital": "Carry", "trait": "T", "from": "idle", "event": event, "payload": {} });
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program,
                        from_json(serde_json::json!([
                            req("PUT"),
                            req("HAS_ITEM"),
                            req("HAS_BODY"),
                            req("HAS_N")
                        ]))
                        .unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            played[1]["result"]["guard"], "pass",
            "the appended object is there: {}",
            played[1]
        );
        assert_eq!(
            played[2]["result"]["guard"], "pass",
            "the bytes read back: {}",
            played[2]
        );
        assert_eq!(
            played[3]["result"]["guard"], "pass",
            "control: the scalar carries"
        );
    }

    #[test]
    fn step_seeds_nested_arrays_of_objects_and_keeps_the_unseeded_siblings() {
        let host = ProgramHost;
        let obj =
            |props: serde_json::Value| serde_json::json!({ "type": "object", "properties": props });
        let program = from_json(serde_json::json!({ "name": "JudgeApp", "orbitals": [{ "name": "Judge",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "played", "type": "array", "default": [], "items": obj(serde_json::json!({ "id": { "name": "id", "type": "string" }, "targets": { "name": "targets", "type": "array", "items": obj(serde_json::json!({ "t": { "name": "t", "type": "string" } })) } })) },
                { "name": "judged", "type": "array", "default": [], "items": obj(serde_json::json!({ "id": { "name": "id", "type": "string" }, "verdicts": { "name": "verdicts", "type": "array", "items": obj(serde_json::json!({ "v": { "name": "v", "type": "string" } })) } })) }] },
            "pages": [],
            "traits": [{ "name": "J", "linkedEntity": "Run", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                "transitions": [
                    { "from": "idle", "to": "done", "event": "TARGETS", "guard": ["=", ["object/get", ["array/nth", ["object/get", ["array/nth", "@entity.played", 0], "targets"], 0], "t"], "a"] },
                    { "from": "idle", "to": "done", "event": "VERDICTS", "guard": ["=", ["object/get", ["array/nth", ["object/get", ["array/nth", "@entity.judged", 0], "verdicts"], 0], "v"], "ok"] },
                    { "from": "idle", "to": "done", "event": "NO_JUDGED", "guard": ["=", ["array/len", "@entity.judged"], 0] }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str, entity: serde_json::Value| serde_json::json!({ "orbital": "Judge", "trait": "J", "from": "idle", "event": event, "payload": {}, "entity": entity });
        let full = serde_json::json!({ "played": [{ "id": "p", "targets": [{ "t": "a" }] }], "judged": [{ "id": "j", "verdicts": [{ "v": "ok" }] }] });
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program,
                        from_json(serde_json::json!([
                            req("TARGETS", full.clone()),
                            req("VERDICTS", full),
                            req("TARGETS", serde_json::json!({ "judged": [] })),
                            req("NO_JUDGED", serde_json::json!({ "judged": [] }))
                        ]))
                        .unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            played[0]["result"]["guard"], "pass",
            "nested targets read back: {}",
            played[0]
        );
        assert_eq!(
            played[1]["result"]["guard"], "pass",
            "nested verdicts read back: {}",
            played[1]
        );
        assert_eq!(
            played[2]["result"]["guard"], "pass",
            "seeding judged keeps played: {}",
            played[2]
        );
        assert_eq!(
            played[3]["result"]["guard"], "pass",
            "control: the seeded field itself is replaced"
        );
    }

    #[test]
    fn step_deletes_a_row_an_earlier_request_of_the_same_call_created() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "PApp", "orbitals": [{ "name": "P",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tickets", "fields": [{ "name": "id", "type": "string" }, { "name": "v", "type": "string", "default": "" }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "MAKE", "effects": [["persist", "create", "Ticket", { "id": "tk1", "v": "a" }, { "emit": { "success": "MADE", "failure": "MAKE_FAILED" } }]] },
                    { "from": "idle", "to": "idle", "event": "DROP", "effects": [["persist", "delete", "Ticket", "tk1", { "emit": { "success": "DROPPED", "failure": "DROP_FAILED" } }]] },
                    { "from": "idle", "to": "idle", "event": "MADE" }, { "from": "idle", "to": "idle", "event": "MAKE_FAILED" },
                    { "from": "idle", "to": "idle", "event": "DROPPED" }, { "from": "idle", "to": "idle", "event": "DROP_FAILED" }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str| serde_json::json!({ "orbital": "P", "trait": "T", "from": "idle", "event": event, "payload": {} });
        let both = json(
            &host
                .run(
                    "program/step",
                    &[
                        program.clone(),
                        from_json(serde_json::json!([req("MAKE"), req("DROP")])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            both[1]["result"]["emitted"][0]["type"], "DROPPED",
            "{}",
            both[1]
        );
        let alone = json(
            &host
                .run(
                    "program/step",
                    &[
                        program,
                        from_json(serde_json::json!([req("DROP")])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            alone[0]["result"]["emitted"][0]["type"], "DROP_FAILED",
            "control: no row, not found"
        );
    }

    #[test]
    fn step_reports_the_evaluated_emit_payload() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "EmApp", "orbitals": [{ "name": "Em",
            "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "Req", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["let", [["big", [">", "@payload.n", 10]]],
                        ["emit", "RESPOND", { "status": ["if", "@big", 413, 200], "lit": 7 }]]] }] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Em", "trait": "T", "from": "idle", "event": "GO", "payload": { "n": 3 } }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        let r = &played[0]["result"];
        assert_eq!(r["emitted"][0]["payload"]["status"], 200.0, "{r}");
        assert_eq!(r["emitted"][0]["payload"]["lit"], 7.0, "control: a literal");
        assert_eq!(r["outcomes"][0]["emitted"], r["emitted"]);
    }

    #[test]
    fn step_overrides_a_config_knob_for_the_call() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "KnobApp", "orbitals": [{ "name": "Knob",
            "entity": { "name": "K", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [
                { "name": "T", "linkedEntity": "K",
                  "config": { "mode": { "type": "string", "default": "off" } },
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "on" }],
                    "transitions": [
                        { "from": "idle", "to": "on", "event": "GO", "guard": ["=", "@config.mode", "on"], "effects": [["emit", "WENT", {}]] }
                    ] } },
                { "name": "L", "linkedEntity": "K",
                  "config": { "mode": { "type": "string", "default": "off" } },
                  "listens": [{ "event": "WENT", "triggers": "HEARD", "source": { "kind": "trait", "trait": "T" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "guard": ["=", "@config.mode", "off"] }] } }
            ] }] }))
        .unwrap();
        let req = |config: Option<serde_json::Value>| {
            let mut r = serde_json::json!({ "orbital": "Knob", "trait": "T", "from": "idle", "event": "GO", "payload": {} });
            if let Some(c) = config {
                r["config"] = c;
            }
            r
        };
        let on = || Some(serde_json::json!({ "mode": "on" }));
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program.clone(),
                        from_json(serde_json::json!([req(on()), req(None)])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            played[0]["result"]["guard"], "pass",
            "the overridden knob admits the guard: {}",
            played[0]
        );
        assert_eq!(
            played[0]["result"]["outcomes"][1]["fired"], true,
            "the override is the requested trait's only, a listener keeps its default: {}",
            played[0]
        );
        let default = json(
            &host
                .run(
                    "program/step",
                    &[
                        program.clone(),
                        from_json(serde_json::json!([req(None)])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            default[0]["result"]["guard"], "fail",
            "control: a call that overrides nothing reads the default"
        );
        let split = host
            .run(
                "program/step",
                &[
                    program.clone(),
                    from_json(serde_json::json!([
                        req(on()),
                        req(Some(serde_json::json!({ "mode": "off" })))
                    ]))
                    .unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            split.message.contains("one call takes one value per knob"),
            "{}",
            split.message
        );
        let unknown = host
            .run(
                "program/step",
                &[
                    program.clone(),
                    from_json(serde_json::json!([req(Some(
                        serde_json::json!({ "nope": 1 })
                    ))]))
                    .unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            unknown.message.contains("declares no knob `nope`"),
            "{}",
            unknown.message
        );
        let bad = host
            .run(
                "program/step",
                &[
                    program,
                    from_json(serde_json::json!([req(Some(serde_json::json!("on")))])).unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            bad.message.contains("config must be an object"),
            "{}",
            bad.message
        );
    }

    // G-ORBITAL-CORE-317: a live step runs on the host `orb serve` boots, so `program/inputs { stats }` reads the program session's counters.
    #[test]
    fn a_live_steps_program_inputs_stats_count_the_registered_traits_of_the_served_program() {
        let program = from_json(serde_json::json!({ "name": "StatsApp",
            "orbitals": [{ "name": "Stats",
            "entity": { "name": "S", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [
                { "name": "Reader", "linkedEntity": "S", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "asking", "event": "ASK", "effects": [
                            ["program/inputs", { "stats": true }, { "emit": { "success": "GOT", "failure": "NOGO" } }]] },
                        { "from": "asking", "to": "done", "event": "GOT", "effects": [
                            ["emit", "COUNTED", { "traits": "@payload.value.stats.registeredTraits", "active": "@payload.value.stats.activeInstances" }]] },
                        { "from": "asking", "to": "idle", "event": "NOGO" }
                    ] } },
                { "name": "Other", "linkedEntity": "S", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "NOOP" }] } }
            ] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Stats", "trait": "Reader", "from": "idle", "event": "ASK", "payload": {} }])).unwrap();
        let live = json(&ProgramHost.run("program/step", &[program, requests, from_json(serde_json::json!({ "live": true })).unwrap()]).expect("steps"));
        let counted = live[0]["result"]["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|outcome| outcome["emitted"].as_array().into_iter().flatten())
            .find(|emit| emit["type"] == "COUNTED")
            .unwrap_or_else(|| panic!("the reader's GOT arm emitted COUNTED: {}", live[0]));
        assert!(counted["payload"]["traits"].as_f64().unwrap_or(0.0) >= 2.0, "the served program holds two traits: {counted}");
    }

    #[test]
    fn step_runs_an_os_effect_only_when_the_call_is_live() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "LiveApp",
            "osGrants": { "fs": [], "exec": [], "net": [], "env": ["HOME"], "stdio": [], "sys": [], "desktop": [] },
            "orbitals": [{ "name": "Live",
            "entity": { "name": "L", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "L", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "got" }],
                "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK", "effects": [
                        ["os/getenv", "HOME", { "key": "home", "emit": { "success": "GOT", "failure": "NOGO" } }]] },
                    { "from": "asking", "to": "got", "event": "GOT" },
                    { "from": "asking", "to": "idle", "event": "NOGO" }
                ] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Live", "trait": "T", "from": "idle", "event": "ASK", "payload": {} }])).unwrap();
        let live = json(
            &host
                .run(
                    "program/step",
                    &[
                        program.clone(),
                        requests.clone(),
                        from_json(serde_json::json!({ "live": true })).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        let events: Vec<&str> = live[0]["result"]["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["event"].as_str())
            .collect();
        assert_eq!(
            events,
            vec!["ASK", "GOT"],
            "live: the host answers getenv and its success route runs: {}",
            live[0]
        );
        let replay = json(
            &host
                .run("program/step", &[program.clone(), requests.clone()])
                .expect("steps"),
        );
        assert_eq!(
            replay[0]["result"]["state"]["after"], "asking",
            "control: without live the ask stays pending"
        );
        let bad = host
            .run(
                "program/step",
                &[
                    program,
                    requests,
                    from_json(serde_json::json!({ "live": "yes" })).unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            bad.message.contains("options.live must be a boolean"),
            "{}",
            bad.message
        );
    }

    fn read_file_program(path: &str) -> Value {
        from_json(serde_json::json!({ "name": "LiveRead",
            "osGrants": { "fs": [{ "glob": path, "modes": ["read"] }], "exec": [], "net": [], "env": [], "stdio": [], "sys": [], "desktop": [] },
            "orbitals": [{ "name": "Live",
            "entity": { "name": "L", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "L", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "got" }, { "name": "failed" }],
                "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK", "effects": [
                        ["os/read-file", path, { "key": "r", "emit": { "success": "GOT", "failure": "NOGO" } }]] },
                    { "from": "asking", "to": "got", "event": "GOT" },
                    { "from": "asking", "to": "failed", "event": "NOGO" }
                ] } }] }] }))
        .unwrap()
    }

    fn live_read(path: &str, options: serde_json::Value) -> serde_json::Value {
        let requests = from_json(serde_json::json!([{ "orbital": "Live", "trait": "T", "from": "idle", "event": "ASK", "payload": {} }])).unwrap();
        json(
            &ProgramHost
                .run("program/step", &[read_file_program(path), requests, from_json(options).unwrap()])
                .expect("steps"),
        )
    }

    #[test]
    fn step_live_read_file_delivers_the_success_route() {
        let dir = std::env::temp_dir().join(format!("almadar-live-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let path = file.display().to_string();
        let live = live_read(&path, serde_json::json!({ "live": true }));
        let events: Vec<&str> = live[0]["result"]["outcomes"].as_array().into_iter().flatten().filter_map(|o| o["event"].as_str()).collect();
        assert_eq!(events, vec!["ASK", "GOT"], "{}", live[0]);
        assert_eq!(live[0]["result"]["outcomes"][1]["to"], "got", "{}", live[0]);
        assert_eq!(live[0]["result"]["outcomes"][0]["effects"][0]["status"], "executed", "{}", live[0]);
        let replay = live_read(&path, serde_json::json!({}));
        assert_eq!(replay[0]["result"]["state"]["after"], "asking", "control: without live the ask stays pending");
        let missing = dir.join("missing.txt").display().to_string();
        let miss = live_read(&missing, serde_json::json!({ "live": true }));
        let events: Vec<&str> = miss[0]["result"]["outcomes"].as_array().into_iter().flatten().filter_map(|o| o["event"].as_str()).collect();
        assert_eq!(events, vec!["ASK", "NOGO"], "control: a missing file delivers the failure route: {}", miss[0]);
        assert_eq!(miss[0]["result"]["outcomes"][1]["to"], "failed", "{}", miss[0]);
        let effect = &miss[0]["result"]["outcomes"][0]["effects"][0];
        assert_eq!((effect["status"].as_str(), effect["routed"].as_bool()), (Some("failed"), Some(true)), "the failure was delivered to its route: {}", miss[0]);
    }

    #[test]
    fn step_live_waits_for_open_calls_unless_settle_ms_cuts_them_off() {
        let host = ProgramHost;
        let program = |seconds: &str| {
            from_json(serde_json::json!({ "name": "SleepApp",
                "osGrants": { "fs": [], "exec": ["sleep"], "net": [], "env": [], "stdio": [], "sys": [], "desktop": [] },
                "orbitals": [{ "name": "Sleep",
                "entity": { "name": "S", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "done", "type": "boolean", "default": false }] },
                "pages": [],
                "traits": [{ "name": "T", "linkedEntity": "S", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "running", "event": "RUN", "effects": [
                            ["os/spawn", "sleep", [seconds], { "cwd": null, "env": null, "stdin": "null", "stdout": "null", "stderr": "null", "detached": false },
                                { "key": "spawn", "emit": { "success": "SPAWNED", "failure": "FAILED" } }]] },
                        { "from": "running", "to": "running", "event": "SPAWNED", "effects": [
                            ["os/wait", "@payload.value.pid", { "key": "wait", "emit": { "success": "WAITED", "failure": "FAILED" } }]] },
                        { "from": "running", "to": "done", "event": "WAITED", "effects": [["set", "@entity.done", true]] },
                        { "from": "running", "to": "idle", "event": "FAILED" }
                    ] } }] }] }))
            .unwrap()
        };
        let run = |extra: serde_json::Value| {
            let mut r = serde_json::json!({ "orbital": "Sleep", "trait": "T", "from": "idle", "event": "RUN", "payload": {} });
            r.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            from_json(serde_json::json!([r])).unwrap()
        };
        let live = from_json(serde_json::json!({ "live": true })).unwrap();
        let started = std::time::Instant::now();
        let cut = json(
            &host
                .run(
                    "program/step",
                    &[
                        program("5"),
                        run(serde_json::json!({ "settleMs": 300 })),
                        live.clone(),
                    ],
                )
                .expect("steps"),
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "settleMs cuts the open wait off"
        );
        assert_ne!(
            cut[0]["result"]["entityAfter"]["done"], true,
            "the cut-off call never answered: {}",
            cut[0]
        );
        let waited = json(
            &host
                .run(
                    "program/step",
                    &[program("0.2"), run(serde_json::json!({})), live.clone()],
                )
                .expect("steps"),
        );
        assert_eq!(
            waited[0]["result"]["entityAfter"]["done"], true,
            "control: without settleMs the step waits for the process: {}",
            waited[0]
        );
        let bad = host
            .run(
                "program/step",
                &[
                    program("0"),
                    run(serde_json::json!({ "settleMs": "soon" })),
                    live,
                ],
            )
            .unwrap_err();
        assert!(
            bad.message.contains("settleMs must be a number"),
            "{}",
            bad.message
        );
        let replay = host
            .run(
                "program/step",
                &[program("0"), run(serde_json::json!({ "settleMs": 10 }))],
            )
            .unwrap_err();
        assert!(
            replay
                .message
                .contains("settleMs` applies to a live call only"),
            "control: no cutoff to set without live: {}",
            replay.message
        );
    }

    #[test]
    fn step_live_naming_no_session_seeds_and_reads_the_visitor_session() {
        let program = from_json(serde_json::json!({ "name": "SeedApp",
            "orbitals": [{ "name": "Seed",
            "entity": { "name": "S", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "done", "type": "boolean", "default": false }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "S", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "done" }],
                "transitions": [
                    { "from": "idle", "to": "running", "event": "RUN" },
                    { "from": "running", "to": "done", "event": "WAITED", "effects": [["set", "@entity.done", true]] }
                ] } }] }] }))
        .unwrap();
        let live = from_json(serde_json::json!({ "live": true })).unwrap();
        let play = |step: serde_json::Value| {
            json(&ProgramHost.run("program/step", &[program.clone(), from_json(serde_json::json!([step])).unwrap(), live.clone()]).expect("steps"))
        };
        let unnamed = play(serde_json::json!({ "orbital": "Seed", "trait": "T", "from": "running", "event": "WAITED", "payload": {} }));
        assert_eq!(unnamed[0]["result"]["entityAfter"]["done"], true, "{}", unnamed[0]);
        let named = play(serde_json::json!({ "orbital": "Seed", "trait": "T", "from": "running", "event": "WAITED", "payload": {}, "session": "s1" }));
        assert_eq!(named[0]["result"]["entityAfter"]["done"], true, "control: a named session: {}", named[0]);
    }

    #[test]
    fn step_dispatches_with_the_request_identity_bound_to_the_replay_session() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "SeeApp", "orbitals": [{ "name": "See",
            "entity": { "name": "V", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "V", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "SEEN", { "id": "@user.id" }]] },
                    { "from": "idle", "to": "idle", "event": "MINE", "guard": ["=", "@user.id", "u1"] }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str, identity: Option<serde_json::Value>| {
            let mut r = serde_json::json!({ "orbital": "See", "trait": "T", "from": "idle", "event": event, "payload": {} });
            if let Some(v) = identity {
                r["identity"] = v;
            }
            r
        };
        let u1 = serde_json::json!({ "id": "u1", "email": "u1@example.com" });
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program.clone(),
                        from_json(serde_json::json!([
                            req("MINE", Some(u1.clone())),
                            req("MINE", None),
                            req("WHO", Some(u1)),
                            req("WHO", Some(serde_json::Value::Null))
                        ]))
                        .unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            played[0]["result"]["guard"], "pass",
            "the step identity is @user: {}",
            played[0]
        );
        assert_eq!(
            played[1]["result"]["guard"], "fail",
            "control: without an identity @user is the anonymous viewer: {}",
            played[1]
        );
        assert_eq!(played[2]["result"]["emitted"][0]["payload"]["id"], "u1");
        assert_eq!(
            played[3]["result"]["emitted"][0]["payload"]["id"], "anonymous",
            "control: a null identity is the anonymous viewer: {}",
            played[3]
        );
        let bad = host
            .run(
                "program/step",
                &[
                    program.clone(),
                    from_json(serde_json::json!([req(
                        "WHO",
                        Some(serde_json::json!("u1"))
                    )]))
                    .unwrap(),
                ],
            )
            .unwrap_err();
        assert!(
            bad.message.contains("identity must be an identity object or null"),
            "{}",
            bad.message
        );
        let retired = host
            .run(
                "program/step",
                &[
                    program,
                    from_json(serde_json::json!([{ "orbital": "See", "trait": "T", "from": "idle", "event": "WHO", "viewer": { "id": "u1" } }])).unwrap(),
                ],
            )
            .unwrap_err();
        assert!(retired.message.contains("`viewer` is retired") || retired.message.contains("viewer is retired"), "{}", retired.message);
    }

    #[test]
    fn step_reports_an_os_effect_without_running_or_failing_it() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "OsApp",
            "osGrants": { "env": ["HOME"] },
            "orbitals": [{ "name": "Os",
            "entity": { "name": "O", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "O", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK", "effects": [
                        ["set", "@entity.n", 1],
                        ["os/getenv", "HOME", { "key": "home", "emit": { "success": "GOT", "failure": "NOGO" } }]] },
                    { "from": "asking", "to": "idle", "event": "GOT" },
                    { "from": "asking", "to": "idle", "event": "NOGO" }
                ] } }] }] }))
        .unwrap();
        let requests = from_json(serde_json::json!([{ "orbital": "Os", "trait": "T", "from": "idle", "event": "ASK", "payload": {} }])).unwrap();
        let played = json(
            &host
                .run("program/step", &[program, requests])
                .expect("steps"),
        );
        let r = &played[0]["result"];
        let os = r["effects"]
            .as_array()
            .and_then(|es| es.iter().find(|e| e["type"] == "os/getenv"))
            .cloned();
        assert!(
            os.as_ref().is_some_and(|e| e["status"] != "failed"),
            "the os ask is reported, not failed: {r}"
        );
        assert_eq!(
            r["effects"][0]["status"], "executed",
            "control: the arm's other effect runs"
        );
        assert_eq!(
            r["state"]["after"], "asking",
            "no answer event re-enters the trait: {r}"
        );
        assert_eq!(r["outcomes"].as_array().map(Vec::len), Some(1), "{r}");
    }

    #[test]
    fn step_reports_the_row_the_requested_trait_holds_after_it() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "RowApp", "orbitals": [{ "name": "Row",
            "entity": { "name": "R", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "R", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "BUMP", "effects": [["set", "@entity.n", ["+", "@entity.n", 5]]] },
                    { "from": "idle", "to": "idle", "event": "NOPE", "guard": ["=", 1, 2], "effects": [["set", "@entity.n", 99]] }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str| serde_json::json!({ "orbital": "Row", "trait": "T", "from": "idle", "event": event, "payload": {}, "entity": { "n": 1 } });
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program,
                        from_json(serde_json::json!([req("BUMP"), req("NOPE")])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        assert_eq!(
            played[0]["result"]["entityAfter"]["n"], 6.0,
            "the set shows in the row: {}",
            played[0]
        );
        assert_eq!(
            played[1]["result"]["entityAfter"]["n"], 1.0,
            "control: a request that fires nothing leaves the seeded row: {}",
            played[1]
        );
    }

    #[test]
    fn step_never_reports_an_emit_whose_payload_failed_to_evaluate() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "EmApp", "orbitals": [{ "name": "Em",
            "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "items", "type": "array", "default": [], "items": { "type": "object", "properties": { "id": { "name": "id", "type": "number" } } } }] },
            "pages": [],
            "traits": [{ "name": "T", "linkedEntity": "Req", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["emit", "BAD", { "list": ["array/append", ["object/get", ["array/find", "@entity.items", ["fn", "p", ["=", "@p.id", 9]]], "list"], 1] }]] },
                    { "from": "idle", "to": "idle", "event": "LIT", "effects": [["emit", "GOOD", { "lit": 7 }]] }
                ] } }] }] }))
        .unwrap();
        let req = |event: &str| serde_json::json!({ "orbital": "Em", "trait": "T", "from": "idle", "event": event, "payload": {} });
        let played = json(
            &host
                .run(
                    "program/step",
                    &[
                        program,
                        from_json(serde_json::json!([req("GO"), req("LIT")])).unwrap(),
                    ],
                )
                .expect("steps"),
        );
        let r = &played[0]["result"];
        assert_eq!(
            r["emitted"],
            serde_json::json!([]),
            "a failed emit is no emit: {r}"
        );
        assert_eq!(r["effects"][0]["status"], "failed", "{r}");
        assert_eq!(
            played[1]["result"]["emitted"][0]["payload"]["lit"], 7.0,
            "control: a literal emit is reported"
        );
    }

    #[test]
    fn control_a_step_entity_that_is_not_an_object_or_a_now_that_is_not_a_number_is_refused() {
        let host = ProgramHost;
        let program = from_json(serde_json::json!({ "name": "GateApp", "orbitals": [{ "name": "Gating",
            "entity": { "name": "Gate", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "G", "linkedEntity": "Gate", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "transitions": [{ "from": "ready", "to": "ready", "event": "GO" }] } }] }] }))
        .unwrap();
        for (bad, says) in [
            (
                serde_json::json!({ "entity": "ann" }),
                "entity must be an object",
            ),
            (serde_json::json!({ "now": "noon" }), "now must be a number"),
        ] {
            let mut r = serde_json::json!({ "orbital": "Gating", "trait": "G", "from": "ready", "event": "GO", "payload": {} });
            r.as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            let err = host
                .run(
                    "program/step",
                    &[program.clone(), from_json(serde_json::json!([r])).unwrap()],
                )
                .unwrap_err();
            assert!(err.message.contains(says), "{}", err.message);
        }
    }

    #[test]
    fn control_a_bad_argument_and_an_op_not_hosted_here_fail_with_a_message() {
        let host = ProgramHost;
        assert!(host
            .run("program/read", &[Value::Number(1.0)])
            .unwrap_err()
            .message
            .contains("expected .lolo text"));
        assert!(host
            .run("program/print", &[Value::Null])
            .unwrap_err()
            .message
            .contains("not a program"));
        assert!(host
            .run("program/nonsense", &[])
            .unwrap_err()
            .message
            .contains("not an op the native program host answers"));
        assert!(host
            .run("program/compose", &[])
            .unwrap_err()
            .message
            .contains("expected a list of programs"));
    }
}

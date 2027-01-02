//! Native resolution helpers shared by CLI programs and execution.

use std::path::{Path, PathBuf};

/// The installed language data `orb language-data` prints: the packs `orbital_core::i18n::packs::discover_vocabulary_packs`
/// finds from the working directory and the user store, or the whole bundle.
pub(crate) fn language_data_json(what: crate::LanguageDataKind) -> anyhow::Result<String> {
    match what {
        crate::LanguageDataKind::Packs => {
            let packs = orbital_core::language_data::vocabulary_packs_value()?;
            Ok(serde_json::to_string(&packs)?)
        }
        crate::LanguageDataKind::Bundle => Ok(orbital_core::language_data::language_bundle_json()?),
    }
}

/// A resolved program written to a directory this run owns; the directory is removed when this is dropped, on every
/// exit path. The name carries a random suffix, so no two runs, in one process or several, share a path.
pub(crate) struct ResolvedProgram {
    dir: tempfile::TempDir,
}

impl ResolvedProgram {
    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join("program.orb")
    }
}

/// A fresh directory under `parent`, named `<prefix><random>` and removed when the guard drops.
pub(crate) fn scratch_dir_in(parent: &Path, prefix: &str) -> anyhow::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(parent)
        .map_err(|e| anyhow::anyhow!("create a scratch directory under {}: {e}", parent.display()))
}

/// [`scratch_dir_in`] under the system temp directory.
pub(crate) fn scratch_dir(prefix: &str) -> anyhow::Result<tempfile::TempDir> {
    scratch_dir_in(&std::env::temp_dir(), prefix)
}

/// Resolve a schema (Inline + Compose + Enrich) into a run-owned directory. Native hosts boot from a path; the CLI
/// owns resolution.
pub(crate) fn resolve_to_temp(path: &Path) -> anyhow::Result<ResolvedProgram> {
    resolve_to_temp_in(path, &orbital_core::read_set::ReadRecorder::new())
}

/// [`resolve_to_temp`] noting every file the resolution reads on `reads`.
fn resolve_to_temp_in(path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<ResolvedProgram> {
    let schema = orbital_compiler::phases::parse_file_with(path, reads)
        .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?;
    resolve_schema_into(&std::env::temp_dir(), schema, path, reads)
}

/// [`resolve_to_temp`] for a program already parsed: `path` is where it was read from, so its relative imports resolve.
pub(crate) fn resolve_schema_to_temp(schema: orbital_core::OrbitalSchema, path: &Path) -> anyhow::Result<ResolvedProgram> {
    resolve_schema_into(&std::env::temp_dir(), schema, path, &orbital_core::read_set::ReadRecorder::new())
}

/// A resolution written to disk is kept there (a command's derived cache, the caller's own files), never also held in
/// this process's resolve cache for the rest of the run.
fn resolve_schema_into(parent: &Path, schema: orbital_core::OrbitalSchema, path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<ResolvedProgram> {
    let mut options = orbital_compiler::CompilerOptions::from_env();
    options.inline.loader_config.reads = reads.clone();
    let (resolved, lazy, _) = orbital_compiler::phases::lazy::resolve_program_with_path(schema, &options, Some(path))
        .map_err(|e| anyhow::anyhow!("resolve {}: {e}", path.display()))?;
    let (resolved, lazy) = (&resolved, &lazy);
    let program = ResolvedProgram { dir: scratch_dir_in(parent, "orbital-dev-")? };
    let out = program.path();
    std::fs::write(&out, serde_json::to_string(resolved)?)?;
    orbital_compiler::phases::lazy::write_resolved_lazy(program.dir.path(), lazy)?;
    Ok(program)
}

use orbital_compiler::phases::lazy::{LazyResolveCache, ResolvedLazy};

/// One `uses lazy` behavior of a resolved program: where it is stored, never its resolved program when the lazy
/// cache holds it (read back one page at a time); a behavior the cache does not hold keeps its program here.
#[derive(serde::Serialize, serde::Deserialize)]
struct LazyPage {
    orbital: String,
    orb_ref: String,
    key: Option<String>,
    held: Option<orbital_core::OrbitalSchema>,
    lazy: Vec<LazyPage>,
}

impl LazyPage {
    fn of(resolved: ResolvedLazy, stored: bool) -> Self {
        let stored_here = stored && resolved.cache_key.is_some();
        LazyPage {
            orbital: resolved.orbital,
            orb_ref: resolved.orb_ref,
            held: (!stored_here).then_some(resolved.schema),
            key: resolved.cache_key.filter(|_| stored_here),
            lazy: resolved.lazy.into_iter().map(|child| LazyPage::of(child, stored)).collect(),
        }
    }
}

/// The lazy page whose file is `file` (its path joined to its importer's folder), nested pages included.
fn lazy_page_of<'a>(pages: &'a [LazyPage], folder: &str, file: &str) -> Option<&'a LazyPage> {
    pages.iter().find_map(|page| {
        let orb_ref = if folder.is_empty() { page.orb_ref.clone() } else { format!("{folder}/{}", page.orb_ref) };
        if orb_ref == file {
            return Some(page);
        }
        let child_folder = orb_ref.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default();
        lazy_page_of(&page.lazy, &child_folder, file)
    })
}

/// A lazy page whose stored program is gone from the lazy cache (removed or unreadable): the entry resolves again.
#[derive(Debug)]
pub(crate) struct LazyPageGone(pub String);

impl std::fmt::Display for LazyPageGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the lazy behavior `{}` is no longer in the lazy cache", self.0)
    }
}

impl std::error::Error for LazyPageGone {}

/// A program resolved once, with every file its resolution read. Readers share it; none copies it.
pub(crate) struct ResolvedEntry {
    schema: orbital_core::OrbitalSchema,
    lazy: Vec<LazyPage>,
    cache: Option<std::sync::Arc<dyn LazyResolveCache>>,
    reads: orbital_core::read_set::ReadSet,
    /// The file was already a resolved program and is held as it was read (EXEC-LOAD-1).
    read_as_it_is: bool,
    /// The references this resolution resolved, as `program/read { references }` answers them; a serving process keeps none.
    references: Option<ResolvedReferences>,
    /// What this resolution reported that validation reads with it; a serving process keeps none.
    diagnostics: Option<orbital_compiler::phases::validation::report::ResolveDiagnostics>,
    /// The heap building this entry kept, counted by the allocator (EXEC-COST-2).
    held: u64,
    /// The program as `behavior/resolve` answers it, without the `lazySource` each answer names, and the heap it keeps.
    answered: std::sync::OnceLock<(orbital_core::Value, u64)>,
}

/// Every trait and orbital reference a program's own resolution resolved, and each imported file's orbitals once.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResolvedReferences {
    pub(crate) files: orbital_core::Value,
    pub(crate) references: orbital_core::Value,
}

impl ResolvedReferences {
    fn taken(session: &orbital_compiler::phases::inline::InlineSession, path: &Path) -> anyhow::Result<Self> {
        let root = path.parent().ok_or_else(|| anyhow::anyhow!("{} has no directory", path.display()))?;
        let root = std::fs::canonicalize(root).map_err(|e| anyhow::anyhow!("Failed to read {}: {}", root.display(), e))?;
        let answer = session.take_reference_answer(&root);
        Ok(ResolvedReferences {
            files: orbital_core::value_serialize::to_value(&answer.files)?,
            references: orbital_core::value_serialize::to_value(&answer.references)?,
        })
    }
}

impl ResolvedEntry {
    fn new(
        schema: orbital_core::OrbitalSchema,
        lazy: Vec<ResolvedLazy>,
        cache: Option<std::sync::Arc<dyn LazyResolveCache>>,
        reads: orbital_core::read_set::ReadSet,
    ) -> Self {
        let stored = cache.is_some();
        ResolvedEntry { schema, lazy: lazy.into_iter().map(|page| LazyPage::of(page, stored)).collect(), cache, reads, read_as_it_is: false, references: None, diagnostics: None, held: 0, answered: Default::default() }
    }

    pub(crate) fn schema(&self) -> &orbital_core::OrbitalSchema {
        &self.schema
    }

    pub(crate) fn into_schema(self) -> orbital_core::OrbitalSchema {
        self.schema
    }

    pub(crate) fn references(&self) -> Option<&ResolvedReferences> {
        self.references.as_ref()
    }

    /// The program as a value, built by `build` on the first ask and shared by every later one while this entry lives;
    /// the bytes it keeps count against the reopen cache.
    pub(crate) fn answered(
        self: &std::sync::Arc<Self>,
        build: impl FnOnce(&orbital_core::OrbitalSchema) -> anyhow::Result<orbital_core::Value>,
    ) -> anyhow::Result<orbital_core::Value> {
        if let Some((value, _)) = self.answered.get() {
            return Ok(value.clone());
        }
        let kept = orbital_core::alloc_meter::Kept::start();
        let value = build(&self.schema)?;
        let (value, _) = self.answered.get_or_init(|| (value, kept.bytes()));
        RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).recount(self);
        Ok(value.clone())
    }

    pub(crate) fn has_lazy(&self) -> bool {
        !self.lazy.is_empty()
    }

    pub(crate) fn lazy_len(&self) -> usize {
        self.lazy.len()
    }

    fn program_of(&self, page: &LazyPage) -> Result<orbital_core::OrbitalSchema, LazyPageGone> {
        if let Some(held) = &page.held {
            return Ok(held.clone());
        }
        page.key
            .as_deref()
            .zip(self.cache.as_ref())
            .and_then(|(key, cache)| cache.get(key))
            .map(|stored| stored.resolved.schema)
            .ok_or_else(|| LazyPageGone(page.orb_ref.clone()))
    }

    /// The `uses lazy` program whose file is `file`, read from the lazy cache, when the program's own file `importer`
    /// (where its `uses lazy` lines are) and every file that page's resolution read are unchanged: one page is answered
    /// without re-checking every file the whole program read. `None` sends the caller to the full check.
    fn current_lazy_program(&self, importer: &Path, file: &str, reads: &orbital_core::read_set::ReadRecorder) -> Option<orbital_core::OrbitalSchema> {
        if !self.reads.path_is_current(importer) {
            return None;
        }
        let page = lazy_page_of(&self.lazy, "", file)?;
        let stored = self.cache.as_ref()?.get(page.key.as_deref()?)?;
        if !reads.is_current(&stored.reads) {
            return None;
        }
        reads.replay(&stored.reads);
        Some(stored.resolved.schema)
    }

    /// The `uses lazy` program whose file is `file` (its path joined to its importer's folder), read from the lazy
    /// cache; `Ok(None)` when no lazy behavior of this program has that file.
    pub(crate) fn lazy_program(&self, file: &str) -> Result<Option<orbital_core::OrbitalSchema>, LazyPageGone> {
        lazy_page_of(&self.lazy, "", file).map(|page| self.program_of(page)).transpose()
    }

    /// Every lazy behavior with its resolved program, read from the lazy cache for this call only.
    pub(crate) fn lazy_resolved(&self) -> Result<Vec<ResolvedLazy>, LazyPageGone> {
        fn read(entry: &ResolvedEntry, pages: &[LazyPage]) -> Result<Vec<ResolvedLazy>, LazyPageGone> {
            pages
                .iter()
                .map(|page| {
                    Ok(ResolvedLazy {
                        orbital: page.orbital.clone(),
                        orb_ref: page.orb_ref.clone(),
                        schema: entry.program_of(page)?,
                        lazy: read(entry, &page.lazy)?,
                        cache_key: page.key.clone(),
                    })
                })
                .collect()
        }
        read(self, &self.lazy)
    }
}

type ResolvedKey = (PathBuf, String);

/// Programs resolved in this process: every entry a caller still holds, and the most recent few kept for a reopen.
#[derive(Default)]
struct ResolvedCache {
    entries: std::collections::HashMap<ResolvedKey, std::sync::Weak<ResolvedEntry>>,
    recent: std::collections::VecDeque<(std::sync::Arc<ResolvedEntry>, u64)>,
}

/// The bytes the programs kept for a reopen may hold together when `ALMADAR_RESOLVED_CACHE_BYTES` (a deployment's declared
/// `stackEnv`) does not name another figure.
const RESOLVED_CACHE_BYTES: u64 = 256 * 1024 * 1024;

fn resolved_cache_budget() -> u64 {
    static BUDGET: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("ALMADAR_RESOLVED_CACHE_BYTES").ok().and_then(|text| text.parse().ok()).unwrap_or(RESOLVED_CACHE_BYTES)
    });
    *BUDGET
}

/// What a resolved program holds: the heap building it kept, as the allocator counted it.
fn resolved_entry_bytes(entry: &ResolvedEntry) -> u64 {
    entry.held + entry.answered.get().map_or(0, |(_, bytes)| *bytes)
}

/// The bytes the reopen cache holds now, for the held-bytes read (EXEC-COST-2).
pub(crate) fn resolved_cache_bytes() -> u64 {
    RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).held_bytes()
}

impl ResolvedCache {
    fn get(&mut self, key: &ResolvedKey) -> Option<std::sync::Arc<ResolvedEntry>> {
        let entry = self.entries.get(key)?.upgrade();
        match &entry {
            Some(entry) => self.touch(entry),
            None => {
                self.entries.remove(key);
            }
        }
        entry
    }

    fn insert(&mut self, key: ResolvedKey, entry: &std::sync::Arc<ResolvedEntry>) {
        self.entries.insert(key, std::sync::Arc::downgrade(entry));
        self.touch(entry);
        self.entries.retain(|_, held| held.strong_count() > 0);
    }

    fn touch(&mut self, entry: &std::sync::Arc<ResolvedEntry>) {
        self.touch_within(entry, resolved_cache_budget());
    }

    /// `entry` most recent; the oldest are dropped while the kept programs together hold more than `budget`. The newest
    /// stays however large it is, so a reopen of the last program is always fast.
    fn touch_within(&mut self, entry: &std::sync::Arc<ResolvedEntry>, budget: u64) {
        if let Some(at) = self.recent.iter().position(|(kept, _)| std::sync::Arc::ptr_eq(kept, entry)) {
            self.recent.remove(at);
        }
        self.recent.push_front((std::sync::Arc::clone(entry), resolved_entry_bytes(entry)));
        self.evict_over(budget);
    }

    /// A kept entry that grew is counted again; one the cache does not keep (a resolved file) stays unkept.
    fn recount(&mut self, entry: &std::sync::Arc<ResolvedEntry>) {
        if self.recent.iter().any(|(kept, _)| std::sync::Arc::ptr_eq(kept, entry)) {
            self.touch(entry);
        }
    }

    fn evict_over(&mut self, budget: u64) {
        while self.recent.len() > 1 && self.held_bytes() > budget {
            self.recent.pop_back();
        }
    }

    fn held_bytes(&self) -> u64 {
        self.recent.iter().map(|(_, bytes)| bytes).sum()
    }

    fn remove(&mut self, key: &ResolvedKey) {
        if let Some(entry) = self.entries.remove(key).and_then(|held| held.upgrade()) {
            self.recent.retain(|(kept, _)| !std::sync::Arc::ptr_eq(kept, &entry));
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

static RESOLVED: std::sync::LazyLock<std::sync::Mutex<ResolvedCache>> = std::sync::LazyLock::new(Default::default);

/// One gate per program being resolved: a request for a program another thread is resolving waits for that resolution
/// and reads its entry, so a program is never resolved twice at once.
static RESOLVING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<ResolvedKey, std::sync::Arc<std::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);

thread_local! {
    /// The programs this thread is resolving, so a resolution that reaches its own program again does not wait on itself.
    static RESOLVING_HERE: std::cell::RefCell<std::collections::HashSet<ResolvedKey>> = Default::default();
}

/// The compiler settings a resolution depends on besides what it reads.
fn settings_key(options: &orbital_compiler::CompilerOptions) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (label, bytes) in [
        ("packages", format!("{:?}", options.inline.loader_config.packages).into_bytes()),
        ("scopes", format!("{:?}", options.inline.loader_config.scoped_paths).into_bytes()),
        ("nominalize", vec![u8::from(options.nominalize)]),
        ("split_pages", vec![u8::from(options.split_pages)]),
    ] {
        hasher.update(label.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Resolved lazy behaviors kept on disk between processes, under the derived-data directory in one folder per toolchain
/// (this binary and the installed language data): `<key>.json` holds an entry, `<slot>.slot` names a behavior's current key.
/// Whether an entry is still current is the resolver's to decide from its reads; this is storage only.
struct DerivedLazyCache {
    dir: PathBuf,
}

/// Toolchain folders unused this long are removed: another binary (the release `orb` beside `orb-dev`) keeps its own.
const LAZY_TOOLCHAIN_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// The file in a toolchain folder naming who wrote it, a [`FolderWriter`].
const LAZY_BINARY_MARK: &str = "binary";

/// The key naming this binary's compiler code and language data: its lazy cache folder.
fn toolchain_key() -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    feed(&mut hasher, "lazy-resolve", b"1");
    feed_toolchain(&mut hasher).ok()?;
    Some(hasher.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect())
}

/// Who wrote a toolchain folder: the binary, its compiler code, and where the language data it ran with is installed.
#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct FolderWriter {
    binary: PathBuf,
    code: String,
    data: PathBuf,
}

impl FolderWriter {
    fn new(binary: &Path, code: &str, data: &Path) -> Self {
        Self { binary: binary.into(), code: code.into(), data: data.into() }
    }

    /// Whether this writer never reads again what `other` wrote under another toolchain.
    fn replaces(&self, other: &Self) -> bool {
        self.binary == other.binary && (self.code != other.code || self.data == other.data)
    }
}

impl DerivedLazyCache {
    fn in_dir(root: &Path, toolchain: &str) -> Self {
        Self { dir: root.join(toolchain) }
    }

    /// The cache of this binary and language data; `None` when they cannot be identified.
    fn for_toolchain() -> Option<Self> {
        let toolchain = toolchain_key()?;
        let data = &orbital_core::language_data::language_data().ok()?.root;
        let data = std::fs::canonicalize(data).unwrap_or_else(|_| data.clone());
        let writer = FolderWriter::new(&std::env::current_exe().ok()?, orbital_compiler::COMPILER_CODE_HASH, &data);
        Some(Self::open(&derived_dir().join("lazy"), &toolchain, &writer))
    }

    /// The folder for `toolchain` under `root`, marked as written by `writer`: a folder it replaces is removed, and any
    /// other folder unused for the TTL.
    fn open(root: &Path, toolchain: &str, writer: &FolderWriter) -> Self {
        for folder in std::fs::read_dir(root).into_iter().flatten().flatten() {
            if folder.file_name().to_string_lossy() == toolchain {
                continue;
            }
            let mark = std::fs::read_to_string(folder.path().join(LAZY_BINARY_MARK)).ok();
            let replaced = mark.and_then(|mark| orbital_core::json_value::from_json_str::<FolderWriter>(&mark).ok()).is_some_and(|wrote| writer.replaces(&wrote));
            let unused = folder.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > LAZY_TOOLCHAIN_TTL);
            if replaced || unused {
                let _ = std::fs::remove_dir_all(folder.path());
            }
        }
        let cache = Self::in_dir(root, toolchain);
        let mark = serde_json::to_vec(writer).unwrap_or_default();
        if let Err(e) = cache.write(LAZY_BINARY_MARK, &mark) {
            tracing::debug!(target: "almadar:cli:resolve-cache", dir = %cache.dir.display(), error = %e, "lazy cache: binary mark not written");
        }
        cache
    }

    /// `bytes` written to `name` whole or not at all.
    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let staged = tempfile::NamedTempFile::new_in(&self.dir)?;
        std::fs::write(staged.path(), bytes)?;
        staged.persist(self.dir.join(name)).map(|_| ()).map_err(|e| e.error)
    }

    /// Deletes the files named `<prefix>…` but for the `count` written last.
    fn keep_newest(&self, prefix: &str, count: usize) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        files.sort();
        for (_, path) in files.iter().rev().skip(count) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl orbital_compiler::phases::lazy::LazyResolveCache for DerivedLazyCache {
    fn get(&self, key: &str) -> Option<orbital_compiler::phases::lazy::CachedLazy> {
        let raw = std::fs::read(self.dir.join(format!("{key}.json"))).ok()?;
        orbital_core::intern::scope(|| orbital_core::json_value::from_json_slice(&raw)).ok()
    }

    fn put(&self, slot: &str, key: &str, entry: orbital_compiler::phases::lazy::CachedLazyRef<'_>) {
        let slot_file = self.dir.join(format!("{slot}.slot"));
        let stored = orbital_core::def_refs::to_vec_with_defs(&entry).map_err(std::io::Error::other).and_then(|bytes| self.write(&format!("{key}.json"), &bytes));
        if let Err(e) = stored.and_then(|_| {
            if let Ok(old) = std::fs::read_to_string(&slot_file) {
                if old != key {
                    let _ = std::fs::remove_file(self.dir.join(format!("{old}.json")));
                }
            }
            self.write(&format!("{slot}.slot"), key.as_bytes())
        }) {
            tracing::debug!(target: "almadar:cli:resolve-cache", dir = %self.dir.display(), error = %e, "lazy cache: entry not stored");
        }
    }
}

/// A resolved program as it is stored: the program, where its lazy pages are, and every file its resolution read.
#[derive(serde::Serialize)]
struct StoringProgram<'a> {
    schema: &'a orbital_core::OrbitalSchema,
    lazy: &'a [LazyPage],
    reads: &'a orbital_core::read_set::ReadSet,
    #[serde(skip_serializing_if = "Option::is_none")]
    references: Option<&'a ResolvedReferences>,
}

#[derive(serde::Deserialize)]
struct StoredProgram {
    schema: orbital_core::OrbitalSchema,
    lazy: Vec<LazyPage>,
    reads: orbital_core::read_set::ReadSet,
    #[serde(default)]
    references: Option<ResolvedReferences>,
}

impl DerivedLazyCache {
    /// The file a program is stored in: one per program path and compiler settings.
    fn program_file(key: &ResolvedKey) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        feed(&mut hasher, "path", path_bytes(&key.0));
        feed(&mut hasher, "settings", key.1.as_bytes());
        let id: String = hasher.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect();
        format!("program-{id}.json")
    }

    /// Stores `entry` as the program `key` names, replacing what was stored for it; the bytes written, when it was.
    fn put_program(&self, key: &ResolvedKey, entry: &ResolvedEntry) -> Option<usize> {
        let stored = orbital_core::def_refs::to_vec_with_defs(&StoringProgram { schema: &entry.schema, lazy: &entry.lazy, reads: &entry.reads, references: entry.references.as_ref() })
            .map_err(std::io::Error::other)
            .and_then(|bytes| self.write(&Self::program_file(key), &bytes).map(|()| bytes.len()));
        match stored {
            Ok(len) => Some(len),
            Err(e) => {
                tracing::debug!(target: "almadar:cli:resolve-cache", dir = %self.dir.display(), path = %key.0.display(), error = %e, "program not stored");
                None
            }
        }
    }

    fn get_program(&self, key: &ResolvedKey) -> Option<StoredProgram> {
        let raw = std::fs::read(self.dir.join(Self::program_file(key))).ok()?;
        orbital_core::intern::scope(|| orbital_core::json_value::from_json_slice(&raw)).ok()
    }
}

/// How many command lines' results are stored at once; a large app's take tens of megabytes.
const RESULT_FILES: usize = 8;

/// A command's answer as it is stored: the answer and every file the command read, its program and this orb among them.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredAnswer {
    /// The compiler settings of the run ([`settings_key`]): the installed packages and the app's own scope.
    settings: String,
    answer: super::program_command::CommandAnswer,
    reads: orbital_core::read_set::ReadSet,
}

/// Where one command line's answer is stored: the orb that gives it, its program, words and folder, and the user's home
/// name it.
pub(crate) struct AnswerSlot(String);

impl AnswerSlot {
    /// `None` where this process cannot name its own binary or home.
    pub(crate) fn of(program: &Path, command: &str, argv: &[String], cwd: &Path) -> Option<Self> {
        let anchors = orbital_core::runtime::os_host::OsAnchors::of_process();
        Some(Self::given_by(&std::env::current_exe().ok()?, &anchors.home?, program, command, argv, cwd))
    }

    fn given_by(orb: &Path, home: &Path, program: &Path, command: &str, argv: &[String], cwd: &Path) -> Self {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        feed(&mut hasher, "orb", path_bytes(orb));
        feed(&mut hasher, "home", path_bytes(home));
        feed(&mut hasher, "program", path_bytes(program));
        feed(&mut hasher, "command", command.as_bytes());
        for word in argv {
            feed(&mut hasher, "word", word.as_bytes());
        }
        feed(&mut hasher, "cwd", path_bytes(cwd));
        AnswerSlot(format!("answer-{}.json", hasher.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect::<String>()))
    }

    /// The stored answer, while every file its command read is as it was read.
    pub(crate) fn current(&self) -> Option<super::program_command::CommandAnswer> {
        self.current_in(LAZY_CACHE.as_ref()?)
    }

    /// A host that declared folders unchanging checks nothing under them, so an answer from before says nothing there.
    fn checked() -> bool {
        orbital_compiler::CompilerOptions::from_env().inline.loader_config.packages.iter().all(|package| !orbital_core::read_set::is_immutable(&package.root))
    }

    fn current_in(&self, cache: &DerivedLazyCache) -> Option<super::program_command::CommandAnswer> {
        let raw = std::fs::read(cache.dir.join(&self.0)).ok()?;
        let stored: StoredAnswer = orbital_core::json_value::from_json_slice(&raw)
            .inspect_err(|error| tracing::debug!(target: "almadar:cli:resolve-cache", slot = %self.0, %error, "stored answer not readable"))
            .ok()?;
        let same_settings = stored.settings == Self::settings();
        (same_settings && Self::checked() && orbital_core::read_set::ReadRecorder::new().is_current(&stored.reads)).then_some(stored.answer)
    }

    fn results_file(&self) -> String {
        self.0.replacen("answer-", "results-", 1)
    }

    /// What the program's pure callbacks made when this command line last ran, for a run of `program` by the orb binary
    /// `orb` stamps (EXEC-EVAL-15).
    pub(crate) fn results(&self, program: &Path, orb: &str) -> std::io::Result<std::sync::Arc<orbital_core::evaluator::kept_results::KeptResults>> {
        use sha2::{Digest, Sha256};
        let mut basis = Sha256::new();
        feed(&mut basis, "program", &std::fs::read(program)?);
        feed(&mut basis, "orb", orb.as_bytes());
        let operators = orbital_core::language_data::operator_data().map_err(std::io::Error::other)?;
        feed(&mut basis, "operators", operators.operators.as_bytes());
        let stored = LAZY_CACHE.as_ref().and_then(|cache| std::fs::read(cache.dir.join(self.results_file())).ok());
        Ok(orbital_core::evaluator::kept_results::KeptResults::from_store(stored.as_deref(), basis.finalize().into()))
    }

    /// Stores what this run's callbacks made, beside those of the other command lines run last.
    pub(crate) fn keep_results(&self, results: &orbital_core::evaluator::kept_results::KeptResults) {
        let Some(cache) = LAZY_CACHE.as_ref() else { return };
        let (reused, computed) = results.counts();
        let stored = results.to_store().map_err(std::io::Error::other).and_then(|bytes| cache.write(&self.results_file(), &bytes).map(|()| bytes.len()));
        tracing::debug!(target: "almadar:cli:resolve-cache", slot = %self.0, reused, computed, ?stored, "kept results");
        cache.keep_newest("results-", RESULT_FILES);
    }

    /// The compiler settings a run begins with.
    pub(crate) fn settings() -> String {
        settings_key(&orbital_compiler::CompilerOptions::from_env())
    }

    /// Stores `answer`, given under `settings` for the files in `reads`; one that rests on anything no later check covers
    /// is not stored.
    pub(crate) fn keep(&self, answer: &super::program_command::CommandAnswer, settings: String, reads: orbital_core::read_set::ReadSet) {
        if let Some(cache) = LAZY_CACHE.as_ref() {
            self.keep_in(cache, answer, settings, reads);
        }
    }

    fn keep_in(&self, cache: &DerivedLazyCache, answer: &super::program_command::CommandAnswer, settings: String, reads: orbital_core::read_set::ReadSet) {
        if let Some(asked) = reads.unrepeatable() {
            tracing::debug!(target: "almadar:cli:resolve-cache", slot = %self.0, asked, "answer not kept");
            return;
        }
        // A file written while the command read it, or read in two states, leaves a record that does not hold now.
        if !orbital_core::read_set::ReadRecorder::new().is_current(&reads) {
            tracing::debug!(target: "almadar:cli:resolve-cache", slot = %self.0, "answer not kept: a file changed while the command ran");
            return;
        }
        let stored = serde_json::to_vec(&StoredAnswer { settings, answer: answer.clone(), reads }).map_err(std::io::Error::other).and_then(|bytes| cache.write(&self.0, &bytes));
        if let Err(error) = stored {
            tracing::debug!(target: "almadar:cli:resolve-cache", slot = %self.0, %error, "answer not stored");
        }
    }
}

/// The program `key` names as `cache` stored it, while every file its resolution read is unchanged; its lazy pages are
/// read from the same cache.
fn stored_program(cache: &std::sync::Arc<DerivedLazyCache>, key: &ResolvedKey, reads: &orbital_core::read_set::ReadRecorder) -> Option<ResolvedEntry> {
    let kept = orbital_core::alloc_meter::Kept::start();
    let stored = cache.get_program(key).filter(|stored| reads.is_current(&stored.reads))?;
    let mut entry = ResolvedEntry {
        schema: stored.schema,
        lazy: stored.lazy,
        cache: Some(std::sync::Arc::clone(cache) as std::sync::Arc<dyn LazyResolveCache>),
        reads: stored.reads,
        read_as_it_is: false,
        references: stored.references.filter(|_| !orbital_core::runtime::memory_release::serving()),
        diagnostics: None,
        held: 0,
        answered: Default::default(),
    };
    entry.held = kept.bytes();
    Some(entry)
}

static LAZY_CACHE: std::sync::LazyLock<Option<std::sync::Arc<DerivedLazyCache>>> =
    std::sync::LazyLock::new(|| DerivedLazyCache::for_toolchain().map(std::sync::Arc::new));

/// `schema` resolved and stored under `key`, its reads recorded from `begin` (which the caller has already run).
fn store(
    key: ResolvedKey,
    schema: orbital_core::OrbitalSchema,
    options: &orbital_compiler::CompilerOptions,
    path: &Path,
    store_now: bool,
    kept: orbital_core::alloc_meter::Kept,
) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    let read_as_it_is = schema.resolved.is_some();
    let done = orbital_compiler::phases::lazy::resolve_program_with_path(schema, options, Some(path));
    let reads = options.inline.loader_config.reads.end();
    let (schema, lazy, _) = done.map_err(|e| anyhow::anyhow!("resolve {}: {e}", path.display()))?;
    let references = options.inline.session.as_ref().map(|session| ResolvedReferences::taken(session, path)).transpose()?;
    let diagnostics = options.inline.session.as_ref().map(orbital_compiler::phases::validation::report::ResolveDiagnostics::take);
    let mut entry = ResolvedEntry::new(schema, lazy, options.lazy_cache.0.clone(), reads);
    entry.read_as_it_is = read_as_it_is;
    entry.references = references;
    entry.diagnostics = diagnostics;
    entry.held = kept.bytes();
    let entry = std::sync::Arc::new(entry);
    // A resolved file is its own cache (EXEC-LOAD-1): holding it too would pin every program a host loads and unloads.
    if read_as_it_is {
        return Ok(entry);
    }
    let mut stored_bytes = None;
    if let (Some(cache), true) = (LAZY_CACHE.as_ref(), store_now) {
        stored_bytes = tracing::info_span!(target: orbital_core::logging::ns::CLI, "store").in_scope(|| cache.put_program(&key, &entry));
    } else if let Some(cache) = LAZY_CACHE.as_ref() {
        let (cache, stored, key) = (std::sync::Arc::clone(cache), std::sync::Arc::clone(&entry), key.clone());
        #[allow(clippy::disallowed_methods)] // the program cache write: file I/O, never a kernel step
        std::thread::spawn(move || {
            cache.put_program(&key, &stored);
            orbital_core::runtime::memory_release::release_freed_memory();
        });
    }
    let mut resolved = RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    resolved.insert(key, &entry);
    tracing::debug!(
        target: "almadar:cli:resolve-cache",
        path = %path.display(),
        outcome = "miss",
        stored_bytes = ?stored_bytes,
        entries = resolved.len(),
        "resolve cache"
    );
    Ok(entry)
}

/// The program at `path` resolved once per path and compiler settings in this process, reused while every file the
/// resolution read, the program's own file included, is as it was read.
pub(crate) fn resolved_file(path: &Path) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    resolved_file_split(path, false)
}

/// [`resolved_file`] with the program's second and later pages split off as lazy parts when `split_pages`.
pub(crate) fn resolved_file_split(path: &Path, split_pages: bool) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    resolved_file_in(path, split_pages, &orbital_core::read_set::ReadRecorder::new())
}

/// [`resolved_file_split`] noting every file the resolution reads on `reads`, a recorder the caller already holds.
pub(crate) fn resolved_file_in(path: &Path, split_pages: bool, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    let _epoch = reads.epoch();
    let (mut options, key) = resolve_options(path, !orbital_core::runtime::memory_release::serving(), split_pages);
    options.inline.loader_config.reads = reads.clone();
    if let Some(entry) = resolved_hit(&key, path, reads) {
        return Ok(entry);
    }
    let reentrant = RESOLVING_HERE.with(|here| here.borrow().contains(&key));
    let gate = (!reentrant).then(|| {
        let mut gates = RESOLVING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        std::sync::Arc::clone(gates.entry(key.clone()).or_default())
    });
    let held = gate.as_ref().map(|gate| gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    let waited = match gate.is_some().then(|| resolved_hit(&key, path, reads)).flatten().or_else(|| disk_hit(&key, path, reads)) {
        Some(entry) => Ok(entry),
        None => {
            RESOLVING_HERE.with(|here| here.borrow_mut().insert(key.clone()));
            let resolved = match resolved_by_child(&key, path, reads) {
                Some(entry) => Ok(entry),
                None => resolve_uncached(key.clone(), &options, path, false),
            };
            RESOLVING_HERE.with(|here| here.borrow_mut().remove(&key));
            resolved
        }
    };
    drop(held);
    if let Some(gate) = gate {
        let mut gates = RESOLVING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if std::sync::Arc::strong_count(&gate) == 2 {
            gates.remove(&key);
        }
    }
    waited
}

/// The program `key` names read back from disk (see [`stored_program`]) and kept as a memory entry; its reads replay.
fn disk_hit(key: &ResolvedKey, path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> Option<std::sync::Arc<ResolvedEntry>> {
    let entry = std::sync::Arc::new(stored_program(LAZY_CACHE.as_ref()?, key, reads)?);
    orbital_core::runtime::memory_release::release_freed_memory();
    reads.replay(&entry.reads);
    let mut resolved = RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    resolved.insert(key.clone(), &entry);
    tracing::debug!(target: "almadar:cli:resolve-cache", path = %path.display(), outcome = "disk-hit", entries = resolved.len(), "resolve cache");
    Some(entry)
}

/// The cached entry for `key` while every file its resolution read is unchanged; a hit replays those reads.
fn resolved_hit(key: &ResolvedKey, path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> Option<std::sync::Arc<ResolvedEntry>> {
    let mut resolved = RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = resolved.get(key).filter(|entry| reads.is_current(&entry.reads))?;
    reads.replay(&entry.reads);
    tracing::debug!(target: "almadar:cli:resolve-cache", path = %path.display(), outcome = "hit", entries = resolved.len(), "resolve cache");
    Some(entry)
}

// How many programs this thread read, lowered and resolved from their sources rather than from a cache.
#[cfg(test)]
thread_local! {
    pub(crate) static RESOLVES_FROM_SOURCE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `path` read and resolved with the cache unlocked: a build-time describe resolves the program it names through this cache.
fn resolve_uncached(key: ResolvedKey, options: &orbital_compiler::CompilerOptions, path: &Path, store_now: bool) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    #[cfg(test)]
    RESOLVES_FROM_SOURCE.with(|n| n.set(n.get() + 1));
    let reads = &options.inline.loader_config.reads;
    let _epoch = reads.epoch();
    let kept = orbital_core::alloc_meter::Kept::start();
    reads.begin();
    let parsed = reads.read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path.display(), e))
        .and_then(|content| {
            warm_imports(&content, options, path);
            tracing::info_span!(target: orbital_core::logging::ns::CLI, "parse").in_scope(|| crate::utils::parse_schema_auto_in(&content, &path.display().to_string(), reads))
                .map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", path.display(), e))
        });
    let schema = match parsed {
        Ok(schema) => schema,
        Err(e) => {
            reads.end();
            return Err(e);
        }
    };
    store(key, schema, options, path, store_now, kept)
}

/// Lowers the files a `.lolo` program uses on worker threads before the program itself lowers, so the contract checks of
/// its lowering read each of them lowered instead of lowering them one after another.
fn warm_imports(content: &str, options: &orbital_compiler::CompilerOptions, path: &Path) {
    if path.extension().is_none_or(|ext| ext != "lolo") {
        return;
    }
    let Ok(program) = orbital_lolo::parse_str(content) else {
        return;
    };
    let mut imports: Vec<String> = Vec::new();
    for declaration in program.uses.iter().chain(program.orbitals.iter().flat_map(|orbital| orbital.uses.iter())) {
        if !imports.contains(&declaration.path) {
            imports.push(declaration.path.clone());
        }
    }
    let _ = orbital_compiler::loader::prelower(&options.inline.loader_config, Some(path), &imports, &Default::default());
}

/// A server resolves a program it has not stored in a child copy of this orb, which stores it before it exits, and
/// reads the stored program back: the resolve's heap ends with the child instead of staying fragmented in the server
/// (P-049). `None` (resolve here) outside a server, without a disk cache, for a file that is resolved already (a child
/// would store nothing), or when the child stored nothing.
fn resolved_by_child(key: &ResolvedKey, path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> Option<std::sync::Arc<ResolvedEntry>> {
    if !orbital_core::runtime::memory_release::serving() || LAZY_CACHE.is_none() {
        return None;
    }
    if CHILD_REFUSED.load(std::sync::atomic::Ordering::Relaxed) || states_it_is_resolved(path) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new(exe)
        .arg("__resolve")
        .arg(path)
        .arg("--toolchain")
        .arg(toolchain_key()?)
        .env(crate::utils::bootstrap::HANDED_OFF_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .output()
        .ok()?;
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    if note_toolchain_refusal(&reply) {
        return None;
    }
    if reply.get("stored").and_then(serde_json::Value::as_bool) != Some(true) {
        tracing::debug!(target: "almadar:cli:resolve-cache", path = %path.display(), reply = %reply, "resolved here after the child");
        return None;
    }
    let hit = disk_hit(key, path, reads);
    if hit.is_none() {
        let folder = LAZY_CACHE.as_ref().map(|cache| cache.dir.display().to_string()).unwrap_or_default();
        tracing::error!(target: "almadar:cli:resolve-cache", path = %path.display(), key = ?key, folder = %folder, "the child stored the program but the cache has no entry for this key; resolving here");
    }
    hit
}

/// Whether the `.orb` file at `path` carries the stamp of a resolved program, read without building the program.
fn states_it_is_resolved(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    struct Stamp {
        resolved: Option<serde::de::IgnoredAny>,
    }
    if path.extension().is_none_or(|ext| ext != "orb") {
        return false;
    }
    std::fs::read(path).ok().and_then(|text| orbital_core::json_value::from_json_slice::<Stamp>(&text).ok()).is_some_and(|stamp| stamp.resolved.is_some())
}

/// Set once a child refused for a toolchain mismatch: the server's binary was replaced, so no child is asked again.
static CHILD_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `reply` is a toolchain refusal; the first one in this process logs the error that says to restart.
fn note_toolchain_refusal(reply: &serde_json::Value) -> bool {
    let refused = reply.get("toolchainMismatch").is_some();
    if refused && !CHILD_REFUSED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::error!(target: "almadar:cli:resolve-cache", reply = %reply, "orb binary replaced under a running server; restart it");
    }
    refused
}

/// The bootloader's internal `__resolve` entry: resolve the program at `path` the way [`resolved_file`] does and store it
/// in the disk cache before answering `{ stored }` (or `{ error }`) on stdout.
pub(crate) fn resolve_child(path: &Path, parent_toolchain: Option<&str>) -> serde_json::Value {
    if let Some(parent) = parent_toolchain {
        let child = toolchain_key();
        if child.as_deref() != Some(parent) {
            return serde_json::json!({ "toolchainMismatch": { "parent": parent, "child": child } });
        }
    }
    let (options, key) = resolve_options(path, false, false);
    match resolve_uncached(key, &options, path, true) {
        Ok(entry) => serde_json::json!({ "stored": !entry.read_as_it_is && LAZY_CACHE.is_some() }),
        Err(e) => serde_json::json!({ "error": e.to_string() }),
    }
}

/// The program at `path` this process already resolved, whether or not every file it read is still unchanged: a caller
/// that needs only part of it checks that part ([`ResolvedEntry::current_lazy_program`]).
fn held_entry(path: &Path, split_pages: bool) -> Option<std::sync::Arc<ResolvedEntry>> {
    let (_, key) = resolve_options(path, false, split_pages);
    RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key)
}

/// The options `path` resolves with (the lazy cache attached, and with `references` a session that collects the
/// references the resolution resolves) and the key its resolution is held under.
fn resolve_options(path: &Path, references: bool, split_pages: bool) -> (orbital_compiler::CompilerOptions, ResolvedKey) {
    let mut options = orbital_compiler::CompilerOptions::from_env();
    options.split_pages = split_pages;
    if references {
        let session = orbital_compiler::phases::inline::InlineSession::default();
        session.collect_references();
        options.inline.session = Some(session);
    }
    if let Some(cache) = LAZY_CACHE.as_ref() {
        options.lazy_cache = orbital_compiler::phases::lazy::LazyCache(Some(std::sync::Arc::clone(cache) as std::sync::Arc<dyn orbital_compiler::phases::lazy::LazyResolveCache>));
    }
    let key = (path.to_path_buf(), settings_key(&options));
    (options, key)
}

/// The program at `path` with every trait's `@config` reads left as written, resolved for the prover alone: it is not
/// stored, and its lazy behaviors do not touch the shared lazy cache.
pub(crate) fn resolved_file_for_prover(path: &Path) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    let mut options = orbital_compiler::CompilerOptions::from_env();
    let session = orbital_compiler::phases::inline::InlineSession::default();
    session.keep_config_reads();
    options.inline.session = Some(session);
    let key = (path.to_path_buf(), format!("{}+config-reads", settings_key(&options)));
    resolve_uncached(key, &options, path, false)
}

/// [`resolved_file`] once more after a lazy page it named left the lazy cache: the program is resolved again.
fn resolved_file_again(path: &Path, split_pages: bool) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    let (_, key) = resolve_options(path, false, split_pages);
    RESOLVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
    resolved_file_split(path, split_pages)
}

/// [`resolved_file`] holding the references its resolution resolved: an entry held without them (a serving process
/// keeps none) is resolved once more, collecting them.
pub(crate) fn resolved_file_with_references(path: &Path) -> anyhow::Result<std::sync::Arc<ResolvedEntry>> {
    let entry = resolved_file(path)?;
    if entry.references.is_some() || entry.read_as_it_is {
        return Ok(entry);
    }
    let (options, key) = resolve_options(path, true, false);
    resolve_uncached(key, &options, path, false)
}

/// The resolution of the program at `path` that validation reads, with every file it read: none for a program with lazy
/// behaviors (validation joins them into one program) or read as it is, or one held without what its resolution reported.
pub(crate) fn held_resolution(
    path: &Path,
    reads: &orbital_core::read_set::ReadRecorder,
) -> Option<(orbital_core::OrbitalSchema, orbital_compiler::phases::validation::report::ResolveDiagnostics, orbital_core::read_set::ReadSet)> {
    let entry = resolved_file_in(path, false, reads).ok()?;
    if entry.read_as_it_is || entry.has_lazy() {
        return None;
    }
    let diagnostics = entry.diagnostics.clone()?;
    Some((entry.schema.clone(), diagnostics, entry.reads.clone()))
}

/// The program at `path` and every lazy behavior with its resolved program, read for this call.
pub(crate) fn resolved_with_lazy(path: &Path) -> anyhow::Result<(std::sync::Arc<ResolvedEntry>, Vec<ResolvedLazy>)> {
    let entry = resolved_file(path)?;
    match entry.lazy_resolved() {
        Ok(lazy) => Ok((entry, lazy)),
        Err(_) => {
            let entry = resolved_file_again(path, false)?;
            let lazy = entry.lazy_resolved()?;
            Ok((entry, lazy))
        }
    }
}

/// The `uses lazy` program of the program at `path` whose file is `file`; `Ok(None)` when it has none with that file.
pub(crate) fn resolved_lazy_page(path: &Path, file: &str, split_pages: bool) -> anyhow::Result<Option<orbital_core::OrbitalSchema>> {
    let reads = orbital_core::read_set::ReadRecorder::new();
    let _epoch = reads.epoch();
    if let Some(page) = held_entry(path, split_pages).and_then(|entry| entry.current_lazy_program(path, file, &reads)) {
        return Ok(Some(page));
    }
    match resolved_file_in(path, split_pages, &reads)?.lazy_program(file) {
        Ok(page) => Ok(page),
        Err(_) => Ok(resolved_file_again(path, split_pages)?.lazy_program(file)?),
    }
}

/// [`resolve_to_temp`] for a command program: one std ships is resolved once per state of the files its resolution
/// read and cached under the derived-data directory; any other program resolves as usual.
pub(crate) fn resolve_command_to_temp(path: &Path, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<ResolvedProgram> {
    match std_command_key(path)? {
        Some((stem, key)) => cached_resolve(
            &derived_dir().join("programs"),
            &std::env::temp_dir(),
            &stem,
            &key,
            reads,
            |reads| resolve_to_temp_in(path, reads),
        ),
        None => resolve_to_temp_in(path, reads),
    }
}

/// The derived-data directory the command caches live under.
fn derived_dir() -> PathBuf {
    match std::env::var_os("ALMADAR_DERIVED_CACHE") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => orbital_core::behavior_packages::user_home_dir().unwrap_or_default().join(".almadar").join("derived"),
    }
}

/// A path as the bytes the file system holds, so two paths that differ only in non-UTF-8 bytes key differently.
fn path_bytes(path: &Path) -> &[u8] {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    }
    #[cfg(not(unix))]
    {
        path.as_os_str().as_encoded_bytes()
    }
}

/// One length-framed field of a cache key.
fn feed(hasher: &mut sha2::Sha256, label: &str, bytes: &[u8]) {
    use sha2::Digest;
    hasher.update((label.len() as u64).to_le_bytes());
    hasher.update(label.as_bytes());
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// What a cached resolution depends on besides its sources: this binary and the installed language data.
fn feed_toolchain(hasher: &mut sha2::Sha256) -> anyhow::Result<()> {
    feed_toolchain_with(hasher, orbital_compiler::COMPILER_CODE_HASH)
}

/// [`feed_toolchain`] for a given compiler code hash, so a test can compare a same-code hit with a new-code miss.
fn feed_toolchain_with(hasher: &mut sha2::Sha256, code_hash: &str) -> anyhow::Result<()> {
    feed(hasher, "compiler-code", code_hash.as_bytes());
    let data = orbital_core::language_data::language_data().map_err(|e| anyhow::anyhow!("{}: {e}", e.code()))?;
    for (label, text) in [
        ("patterns", &data.patterns),
        ("mapping", &data.component_mapping),
        ("events", &data.event_contracts),
        ("services", &data.services),
        ("binding", &data.binding_rules),
        ("types", &data.program_types),
        ("protocols", &data.protocols),
    ] {
        feed(hasher, label, text.as_bytes());
    }
    Ok(())
}

/// The entry name of `program` resolved against the std tree at `roots`: one per tree, so trees never evict each other.
fn entry_stem(program: &Path, roots: &[PathBuf]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for root in roots {
        feed(&mut hasher, "root", path_bytes(root));
    }
    let tree: String = hasher.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{}~{tree}", program_stem(program))
}

/// The cache entry name and key of a std command program, `None` for a program std does not ship. The key holds what
/// resolution depends on besides the files it reads: this binary, the language data and the resolve options.
fn std_command_key(path: &Path) -> anyhow::Result<Option<(String, String)>> {
    use sha2::{Digest, Sha256};
    let options = orbital_compiler::CompilerOptions::from_env();
    if options.discovery_error.is_some() {
        return Ok(None);
    }
    let packages = &options.inline.loader_config.packages;
    let Some(std) = packages.iter().find(|p| p.name == orbital_core::behavior_packages::STD_PACKAGE) else {
        return Ok(None);
    };
    let program = std::fs::canonicalize(path)?;
    let mut roots: Vec<PathBuf> = vec![std.registry.root().to_path_buf()];
    roots.extend(std.lolo_source.iter().cloned());
    roots.sort();
    roots.dedup();
    if !roots.iter().any(|root| program.starts_with(root)) {
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    feed(&mut hasher, "resolve", b"2");
    feed_toolchain(&mut hasher)?;
    feed(&mut hasher, "package", format!("{}@{}:{}", std.name, std.version, std.prefix).as_bytes());
    feed(&mut hasher, "program", path_bytes(&program));
    feed(&mut hasher, "nominalize", if options.nominalize { b"1" } else { b"0" });
    let app_root = options.inline.loader_config.scoped_paths.get(orbital_compiler::phases::APP_SCOPE);
    feed(&mut hasher, "app-root", app_root.map_or(&[][..], |p| path_bytes(p)));
    for root in &roots {
        feed(&mut hasher, "tree", path_bytes(root));
    }
    let key = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(Some((entry_stem(&program, &roots), key)))
}

fn program_stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The resolved program cached under `cache/<stem>-<key>` with the files `build` read: a hit, while every one of them is
/// as it was read, copies the entry to a fresh run-owned directory under `parent`; a miss runs `build` and stores its
/// directory, replacing the stem's older entries. An entry appears whole or not at all.
fn cached_resolve(
    cache: &Path,
    parent: &Path,
    stem: &str,
    key: &str,
    reads: &orbital_core::read_set::ReadRecorder,
    build: impl FnOnce(&orbital_core::read_set::ReadRecorder) -> anyhow::Result<ResolvedProgram>,
) -> anyhow::Result<ResolvedProgram> {
    let _epoch = reads.epoch();
    let entry = cache.join(format!("{stem}-{key}"));
    if entry.join("program.orb").is_file() {
        let _read = entry_lock(cache, stem, key, false)?;
        if let Some(program) = cached_entry(&entry, parent, stem, reads)? {
            return Ok(program);
        }
    }
    reads.begin();
    let built = build(reads);
    let built_reads = reads.end();
    reads.replay(&built_reads);
    let program = built?;
    std::fs::create_dir_all(cache)?;
    let staging = tempfile::Builder::new()
        .prefix(&format!("{stem}-{key}."))
        .suffix(".tmp")
        .tempdir_in(cache)?;
    copy_tree(program.dir.path(), staging.path())?;
    std::fs::write(staging.path().join(READS_FILE), serde_json::to_vec(&built_reads)?)?;
    let staged = staging.keep();
    let _write = entry_lock(cache, stem, key, true)?;
    if entry.exists() {
        let retired = tempfile::Builder::new().prefix(&format!("{stem}-{key}.")).suffix(".old").tempdir_in(cache)?.keep();
        match std::fs::rename(&entry, retired.join("entry")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let _ = std::fs::remove_dir_all(&retired);
    }
    if std::fs::rename(&staged, &entry).is_err() {
        let _ = std::fs::remove_dir_all(&staged);
    }
    tracing::debug!(target: "almadar:cli:resolve-cache", stem, outcome = "disk-miss", reads = built_reads.paths().count(), "command cache");
    for old in std::fs::read_dir(cache)?.flatten() {
        let name = old.file_name().to_string_lossy().into_owned();
        let other_key = |n: &str| n.rsplit_once('-').is_some_and(|(s, k)| s == stem && k != key);
        let stale = (!name.contains('.') && other_key(&name))
            || name.strip_suffix(".lock").is_some_and(other_key)
            || (name.starts_with(&format!("{stem}-")) && name.ends_with(".old"));
        if stale {
            let _ = if old.file_type().is_ok_and(|t| t.is_dir()) { std::fs::remove_dir_all(old.path()) } else { std::fs::remove_file(old.path()) };
        }
    }
    Ok(program)
}

/// The entry at `entry` copied to a fresh run-owned directory under `parent` while every file its resolution read is as
/// it was read; `None` when there is no entry, it is stale, or another run replaced it while this one read it.
fn cached_entry(entry: &Path, parent: &Path, stem: &str, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<Option<ResolvedProgram>> {
    let vanished = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let raw = match std::fs::read(entry.join(READS_FILE)) {
        Ok(raw) => raw,
        Err(e) if vanished(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stored: orbital_core::read_set::ReadSet = orbital_core::json_value::from_json_slice(&raw)?;
    if !reads.is_current(&stored) {
        tracing::debug!(target: "almadar:cli:resolve-cache", stem, outcome = "disk-stale", "command cache");
        return Ok(None);
    }
    let program = ResolvedProgram { dir: scratch_dir_in(parent, "orbital-cmd-")? };
    match copy_tree(entry, program.dir.path()) {
        Ok(()) if program.path().is_file() => {}
        Ok(()) => return Ok(None),
        Err(e) if vanished(&e) => {
            tracing::debug!(target: "almadar:cli:resolve-cache", stem, outcome = "disk-replaced", "command cache");
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    }
    reads.replay(&stored);
    tracing::debug!(target: "almadar:cli:resolve-cache", stem, outcome = "disk-hit", "command cache");
    Ok(Some(program))
}

/// The lock that orders runs sharing one cache entry: readers copy it under a shared lock, a writer swaps it under an
/// exclusive one, so no run reads an entry another run is replacing.
fn entry_lock(cache: &Path, stem: &str, key: &str, exclusive: bool) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(cache)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(cache.join(format!("{stem}-{key}.lock")))?;
    if exclusive { file.lock()? } else { file.lock_shared()? }
    Ok(file)
}

/// The files a cache entry's resolution read, beside the resolved program.
const READS_FILE: &str = "reads.json";

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == READS_FILE {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_compiler::phases::lazy::{CachedLazy, LazyResolveCache, ResolvedLazy};
    use std::cell::Cell;

    #[test]
    fn only_the_results_of_the_command_lines_run_last_stay_stored() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache { dir: dir.path().to_path_buf() };
        cache.write("answer-a.json", b"kept").unwrap();
        for n in 0..5u64 {
            let name = format!("results-{n}.json");
            cache.write(&name, b"{}").unwrap();
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + n);
            std::fs::File::options().write(true).open(dir.path().join(name)).unwrap().set_modified(at).unwrap();
        }
        cache.keep_newest("results-", 2);
        let mut left: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["answer-a.json", "results-3.json", "results-4.json"]);
    }

    #[test]
    fn an_answer_of_one_orb_is_never_given_by_another() {
        let slot = |orb: &str, home: &str| AnswerSlot::given_by(Path::new(orb), Path::new(home), Path::new("/p/validate.lolo"), "validate", &["a.lolo".to_string()], Path::new("/w")).0;
        assert_ne!(slot("/bin/orb", "/home/a"), slot("/bin/orb-dev", "/home/a"), "two binaries");
        assert_ne!(slot("/bin/orb", "/home/a"), slot("/bin/orb", "/home/b"), "two homes, each with its own ~/.orb");
        assert_eq!(slot("/bin/orb", "/home/a"), slot("/bin/orb", "/home/a"), "control: the same command line");
    }

    #[test]
    fn a_toolchain_refusal_stops_every_later_child_resolve() {
        use std::sync::atomic::Ordering;
        let refusal = serde_json::json!({ "toolchainMismatch": { "parent": "a", "child": "b" } });
        assert!(!note_toolchain_refusal(&serde_json::json!({ "stored": true })));
        assert!(!CHILD_REFUSED.load(Ordering::Relaxed));
        assert!(note_toolchain_refusal(&refusal));
        assert!(CHILD_REFUSED.load(Ordering::Relaxed));
        let key = (PathBuf::from("missing.orb"), String::new());
        assert!(resolved_by_child(&key, Path::new("missing.orb"), &orbital_core::read_set::ReadRecorder::new()).is_none());
        CHILD_REFUSED.store(false, Ordering::Relaxed);
    }

    fn cached(orbital: &str) -> CachedLazy {
        CachedLazy {
            resolved: ResolvedLazy {
                orbital: orbital.to_string(),
                orb_ref: format!("lazy/{orbital}.orb"),
                schema: orbital_core::json_value::from_json_value(&serde_json::json!({ "name": orbital, "orbitals": [] })).unwrap(),
                lazy: Vec::new(),
                cache_key: None,
            },
            reads: orbital_core::read_set::ReadSet::default(),
        }
    }

    #[test]
    fn a_resolved_lazy_behavior_stored_on_disk_is_read_back_by_a_later_process() {
        let root = tempfile::tempdir().unwrap();
        DerivedLazyCache::in_dir(root.path(), "tool-a").put("slot-1", "key-1", cached("Late").as_ref());
        let later = DerivedLazyCache::in_dir(root.path(), "tool-a");
        assert_eq!(later.get("key-1").map(|e| e.resolved.orbital), Some("Late".to_string()));
        assert!(later.get("key-2").is_none(), "control: a key never stored is a miss");
    }

    #[test]
    fn storing_a_lazy_behavior_again_replaces_its_older_entry_and_keeps_other_behaviors() {
        let root = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache::in_dir(root.path(), "tool-a");
        cache.put("slot-1", "old", cached("Late").as_ref());
        cache.put("slot-2", "other", cached("Other").as_ref());
        cache.put("slot-1", "new", cached("Late").as_ref());
        assert!(cache.get("old").is_none(), "the slot's older entry is gone");
        assert!(cache.get("new").is_some() && cache.get("other").is_some());
    }

    #[test]
    fn edge_an_unreadable_entry_and_another_toolchains_entry_are_misses() {
        let root = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache::in_dir(root.path(), "tool-a");
        cache.put("slot-1", "key-1", cached("Late").as_ref());
        assert!(DerivedLazyCache::in_dir(root.path(), "tool-b").get("key-1").is_none(), "a newer binary never reads an older one's entries");
        let file = std::fs::read_dir(root.path().join("tool-a")).unwrap().flatten().find(|e| e.file_name().to_string_lossy().ends_with("key-1.json")).unwrap().path();
        std::fs::write(&file, "not json").unwrap();
        assert!(cache.get("key-1").is_none(), "a corrupt entry is resolved again, never trusted");
    }

    #[test]
    fn a_new_toolchain_folder_replaces_the_folders_the_same_binary_wrote() {
        let root = tempfile::tempdir().unwrap();
        let dev = &FolderWriter::new(Path::new("/bin/orb-dev.bin"), "code-1", Path::new("/a/core"));
        DerivedLazyCache::open(root.path(), "build-1", dev).put("slot-1", "key-1", cached("Late").as_ref());
        DerivedLazyCache::open(root.path(), "build-2", dev);
        assert!(!root.path().join("build-1").exists(), "the same binary's older folder is removed");
        assert!(root.path().join("build-2").exists());
    }

    #[test]
    fn a_folder_the_same_binary_wrote_for_another_project_stays() {
        let root = tempfile::tempdir().unwrap();
        let dev = Path::new("/bin/orb-dev.bin");
        let (here, there) = (FolderWriter::new(dev, "code-1", Path::new("/a/core")), FolderWriter::new(dev, "code-1", Path::new("/b/core")));
        DerivedLazyCache::open(root.path(), "here-1", &here).put("slot-1", "key-1", cached("Late").as_ref());
        DerivedLazyCache::open(root.path(), "there-1", &there);
        assert!(DerivedLazyCache::open(root.path(), "here-1", &here).get("key-1").is_some(), "a run in another project removes nothing of this one");
        assert!(root.path().join("there-1").exists());
        DerivedLazyCache::open(root.path(), "here-2", &here);
        assert!(!root.path().join("here-1").exists(), "this project's language data changed");
        assert!(root.path().join("there-1").exists());
        DerivedLazyCache::open(root.path(), "here-3", &FolderWriter::new(dev, "code-2", Path::new("/a/core")));
        assert!(!root.path().join("here-2").exists() && !root.path().join("there-1").exists(), "the binary was rebuilt");
    }

    #[test]
    fn control_another_binarys_folder_and_an_unmarked_folder_stay() {
        let root = tempfile::tempdir().unwrap();
        DerivedLazyCache::open(root.path(), "release-1", &FolderWriter::new(Path::new("/bin/orb"), "code-1", Path::new("/a/core"))).put("slot-1", "key-1", cached("Late").as_ref());
        std::fs::create_dir_all(root.path().join("unmarked")).unwrap();
        DerivedLazyCache::open(root.path(), "build-1", &FolderWriter::new(Path::new("/bin/orb-dev.bin"), "code-1", Path::new("/a/core")));
        assert!(root.path().join("release-1").exists(), "another binary keeps its folder");
        assert!(root.path().join("unmarked").exists(), "a folder that names no binary waits for the TTL");
    }

    #[test]
    fn edge_reopening_the_current_toolchain_keeps_its_entries() {
        let root = tempfile::tempdir().unwrap();
        let dev = &FolderWriter::new(Path::new("/bin/orb-dev.bin"), "code-1", Path::new("/a/core"));
        DerivedLazyCache::open(root.path(), "build-1", dev).put("slot-1", "key-1", cached("Late").as_ref());
        assert!(DerivedLazyCache::open(root.path(), "build-1", dev).get("key-1").is_some());
    }

    fn page(orbital: &str, key: Option<&str>) -> ResolvedLazy {
        let mut resolved = cached(orbital).resolved;
        resolved.cache_key = key.map(str::to_string);
        resolved
    }

    fn entry_over(cache: Option<std::sync::Arc<DerivedLazyCache>>, pages: Vec<ResolvedLazy>) -> ResolvedEntry {
        let kept = orbital_core::alloc_meter::Kept::start();
        let schema = orbital_core::json_value::from_json_value(&serde_json::json!({ "name": "root", "orbitals": [] })).unwrap();
        let mut entry = ResolvedEntry::new(schema, pages, cache.map(|c| c as std::sync::Arc<dyn LazyResolveCache>), orbital_core::read_set::ReadSet::default());
        entry.held = kept.bytes();
        entry
    }

    #[test]
    fn a_lazy_page_the_cache_holds_is_read_from_it_and_not_kept_in_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        cache.put("slot-1", "key-1", cached("Late").as_ref());
        let entry = entry_over(Some(cache), vec![page("Late", Some("key-1"))]);
        assert!(entry.lazy[0].held.is_none(), "the page's program stays on disk");
        let read = entry.lazy_program("lazy/Late.orb").unwrap().expect("the page");
        assert_eq!(read.name, "Late");
        assert!(entry.lazy_program("lazy/Other.orb").unwrap().is_none(), "control: a file no page has");
    }

    fn site_with_post(dir: &Path) -> PathBuf {
        std::fs::write(dir.join("post.orb"), POST).unwrap();
        let path = dir.join("site.orb");
        std::fs::write(&path, SITE).unwrap();
        path
    }

    fn reference_aliases(entry: &ResolvedEntry) -> Vec<String> {
        let references = orbital_core::json_value::value_to_json(&entry.references().expect("references").references);
        references.as_array().expect("a list").iter().map(|r| r["alias"].as_str().unwrap_or_default().to_string()).collect()
    }

    #[test]
    fn a_resolve_holds_the_references_its_resolution_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let entry = resolve_file(&site_with_post(dir.path()));
        assert_eq!(reference_aliases(&entry), ["Why"]);
    }

    #[test]
    fn a_stored_program_reads_back_with_its_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (path.clone(), "settings-a".to_string());
        cache.put_program(&key, &resolve_file(&path));
        assert_eq!(reference_aliases(&stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).expect("stored")), ["Why"]);
    }

    #[test]
    fn control_a_program_stored_without_references_reads_back_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (path.clone(), "settings-a".to_string());
        let resolved = resolve_file(&path);
        let bare = ResolvedEntry { schema: resolved.schema.clone(), lazy: Vec::new(), cache: None, reads: resolved.reads.clone(), read_as_it_is: false, references: None, diagnostics: None, held: 0, answered: Default::default() };
        cache.put_program(&key, &bare);
        assert!(stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).expect("stored").references().is_none());
    }

    #[test]
    fn a_borrowed_lazy_entry_is_stored_as_the_bytes_of_the_owned_entry() {
        let root = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache::in_dir(root.path(), "tool-a");
        let entry = cached("Late");
        cache.put("slot-1", "key-1", entry.as_ref());
        let stored = std::fs::read(root.path().join("tool-a/key-1.json")).unwrap();
        assert_eq!(stored, orbital_core::def_refs::to_vec_with_defs(&entry).unwrap());
    }

    #[test]
    fn put_program_reports_the_bytes_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let resolved = resolve_file(&path);
        let root = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache::in_dir(root.path(), "tool-a");
        let entry = ResolvedEntry { schema: resolved.schema.clone(), lazy: Vec::new(), cache: None, reads: resolved.reads.clone(), read_as_it_is: false, references: None, diagnostics: None, held: 0, answered: Default::default() };
        let key = (path, "settings-a".to_string());
        let len = cache.put_program(&key, &entry).expect("stored");
        assert_eq!(len as u64, std::fs::metadata(root.path().join("tool-a").join(DerivedLazyCache::program_file(&key))).unwrap().len());
    }

    #[test]
    fn a_stored_program_reads_back_as_it_was_resolved_with_its_lazy_pages_and_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let resolved = resolve_file(&path);
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        cache.put("slot-1", "key-1", cached("Late").as_ref());
        let entry = ResolvedEntry { schema: resolved.schema.clone(), lazy: vec![LazyPage::of(page("Late", Some("key-1")), true)], cache: None, reads: resolved.reads.clone(), read_as_it_is: false, references: None, diagnostics: None, held: 0, answered: Default::default() };
        let key = (path.clone(), "settings-a".to_string());
        cache.put_program(&key, &entry);
        let back = stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).expect("stored, and every file it read is unchanged");
        assert_eq!(serde_json::to_value(back.schema()).unwrap(), serde_json::to_value(entry.schema()).unwrap());
        assert!(back.reads.paths().any(|f| f.ends_with("post.orb")), "its reads come back with it");
        assert_eq!(back.lazy_program("lazy/Late.orb").unwrap().map(|p| p.name), Some("Late".to_string()), "its lazy pages read from the same cache");
        assert!(stored_program(&cache, &(path, "settings-b".to_string()), &orbital_core::read_set::ReadRecorder::new()).is_none(), "control: other compiler settings are another program");
    }

    #[test]
    fn a_stored_program_is_not_read_back_once_a_file_it_read_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let resolved = resolve_file(&path);
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (path.clone(), "settings-a".to_string());
        cache.put_program(&key, &resolved);
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        assert!(stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).is_none(), "an import changed, so the program resolves again");
    }

    #[test]
    fn edge_an_unreadable_stored_program_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (path, "settings-a".to_string());
        cache.put_program(&key, &resolve_file(&key.0));
        let file = std::fs::read_dir(root.path().join("tool-a")).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("program-")).unwrap().path();
        std::fs::write(&file, "not json").unwrap();
        assert!(stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).is_none(), "a corrupt program is resolved again, never trusted");
    }

    fn recorded(files: &[&Path]) -> orbital_core::read_set::ReadSet {
        let recorder = orbital_core::read_set::ReadRecorder::new();
        recorder.begin();
        for file in files {
            recorder.read_to_string(file).unwrap();
        }
        recorder.end()
    }

    /// A site importing one lazy page: the site read `site.lolo` and `other.lolo`, the page read `page.lolo`.
    fn site_over_one_page(dir: &Path, cache_root: &Path) -> (PathBuf, ResolvedEntry) {
        let (site, other, page_file) = (dir.join("site.lolo"), dir.join("other.lolo"), dir.join("page.lolo"));
        for file in [&site, &other, &page_file] {
            std::fs::write(file, "one").unwrap();
        }
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(cache_root, "tool-a"));
        let mut stored = cached("Late");
        stored.reads = recorded(&[&page_file]);
        cache.put("slot-1", "key-1", stored.as_ref());
        let schema = orbital_core::json_value::from_json_value(&serde_json::json!({ "name": "site", "orbitals": [] })).unwrap();
        let entry = ResolvedEntry::new(schema, vec![page("Late", Some("key-1"))], Some(cache as std::sync::Arc<dyn LazyResolveCache>), recorded(&[&site, &other, &page_file]));
        (site, entry)
    }

    #[test]
    fn a_lazy_page_whose_own_files_are_unchanged_is_answered_without_rechecking_the_whole_site() {
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (site, entry) = site_over_one_page(dir.path(), root.path());
        std::fs::write(dir.path().join("other.lolo"), "changed").unwrap();
        assert!(!orbital_core::read_set::ReadRecorder::new().is_current(&entry.reads), "the site as a whole is stale");
        let page = entry.current_lazy_program(&site, "lazy/Late.orb", &orbital_core::read_set::ReadRecorder::new()).expect("the page's own files and the site's file are unchanged");
        assert_eq!(page.name, "Late");
    }

    #[test]
    fn control_a_lazy_page_whose_own_file_changed_is_resolved_again() {
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (site, entry) = site_over_one_page(dir.path(), root.path());
        std::fs::write(dir.path().join("page.lolo"), "changed").unwrap();
        assert!(entry.current_lazy_program(&site, "lazy/Late.orb", &orbital_core::read_set::ReadRecorder::new()).is_none());
    }

    #[test]
    fn edge_a_lazy_page_whose_site_file_changed_is_resolved_again() {
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (site, entry) = site_over_one_page(dir.path(), root.path());
        std::fs::write(&site, "changed: it may no longer import the page, or import it otherwise").unwrap();
        assert!(entry.current_lazy_program(&site, "lazy/Late.orb", &orbital_core::read_set::ReadRecorder::new()).is_none());
        assert!(entry.current_lazy_program(&dir.path().join("elsewhere.lolo"), "lazy/Late.orb", &orbital_core::read_set::ReadRecorder::new()).is_none(), "a site file the entry never read");
    }

    #[test]
    fn control_with_no_lazy_cache_a_page_keeps_its_program() {
        let entry = entry_over(None, vec![page("Late", Some("key-1"))]);
        assert!(entry.lazy[0].held.is_some());
        assert_eq!(entry.lazy_program("lazy/Late.orb").unwrap().map(|p| p.name), Some("Late".to_string()));
    }

    #[test]
    fn edge_a_page_gone_from_the_lazy_cache_is_reported_not_answered_empty() {
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let entry = entry_over(Some(cache), vec![page("Late", Some("never-stored"))]);
        assert!(entry.lazy_program("lazy/Late.orb").is_err());
        assert!(entry.lazy_resolved().is_err());
    }

    #[test]
    fn a_lazy_cache_entry_is_stored_with_shared_subtrees_once_and_read_back_whole() {
        let root = tempfile::tempdir().unwrap();
        let cache = DerivedLazyCache::in_dir(root.path(), "tool-a");
        let mut entry = cached("Late");
        entry.resolved.schema = orbital_core::json_value::from_json_value(&serde_json::json!({ "name": "Late", "orbitals": [{ "name": "A", "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [{ "name": "T", "linkedEntity": "E", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "X", "effects": [["set", "@entity.v", { "presets": ["naqsh", "glass", "sand"] }]] },
            { "from": "idle", "to": "idle", "event": "Y", "effects": [["set", "@entity.v", { "presets": ["naqsh", "glass", "sand"] }]] }
        ] } }] }] }))
        .unwrap();
        let plain = serde_json::to_vec(&entry.resolved.schema).unwrap();
        cache.put("slot-1", "key-1", entry.as_ref());
        let stored = std::fs::read_to_string(root.path().join("tool-a/key-1.json")).unwrap();
        assert_eq!(stored.matches("\"sand\"").count(), 1, "{stored}");
        let back = cache.get("key-1").expect("read back");
        assert_eq!(serde_json::to_vec(&back.resolved.schema).unwrap(), plain);
    }

    fn resolved_entry() -> std::sync::Arc<ResolvedEntry> {
        std::sync::Arc::new(entry_over(None, Vec::new()))
    }

    fn insert_within(cache: &mut ResolvedCache, key: ResolvedKey, entry: &std::sync::Arc<ResolvedEntry>, budget: u64) {
        cache.entries.insert(key, std::sync::Arc::downgrade(entry));
        cache.touch_within(entry, budget);
    }

    #[test]
    fn the_resolve_cache_keeps_programs_within_its_byte_budget_and_releases_older_ones() {
        let one = resolved_entry_bytes(&resolved_entry());
        assert!(one > 0, "a resolved program has bytes");
        let mut cache = ResolvedCache::default();
        let keys: Vec<ResolvedKey> = (0..5).map(|i| (PathBuf::from(format!("/p{i}.lolo")), String::new())).collect();
        for key in &keys {
            insert_within(&mut cache, key.clone(), &resolved_entry(), one * 3);
        }
        assert!(cache.get(&keys[0]).is_none() && cache.get(&keys[1]).is_none(), "the oldest are released");
        assert!(keys[2..].iter().all(|key| cache.get(key).is_some()), "the most recent three stay");
        assert_eq!(cache.held_bytes(), one * 3, "the cache counts what it keeps");
    }

    #[global_allocator]
    static METER: orbital_core::alloc_meter::CountingAlloc<std::alloc::System> =
        orbital_core::alloc_meter::CountingAlloc::thread_only(std::alloc::System);

    fn large_program() -> serde_json::Value {
        let traits: Vec<serde_json::Value> = (0..60)
            .map(|t| {
                let transitions: Vec<serde_json::Value> = (0..30)
                    .map(|i| serde_json::json!({ "from": "idle", "to": "idle", "event": format!("E{i}"),
                        "guard": ["=", "@payload.kind", format!("k{i}")],
                        "effects": [["set", "@entity.note", ["str/concat", "@entity.note", format!("step {i} of trait {t}")]], ["emit", "DONE", { "n": i }]] }))
                    .collect();
                let events: Vec<serde_json::Value> = (0..30).map(|i| serde_json::json!({ "key": format!("E{i}") })).collect();
                serde_json::json!({ "name": format!("T{t}"), "linkedEntity": "Row", "emits": [{ "event": "DONE" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions } })
            })
            .collect();
        serde_json::json!({ "name": "large", "orbitals": [{ "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string" }] },
            "traits": traits, "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "T0" }] }] }] })
    }

    // G-CROSS-632: a program read back from disk is counted by the heap it holds, not by its serialized length.
    #[test]
    fn a_stored_program_read_back_counts_the_heap_it_holds() {
        let schema = orbital_core::json_value::from_json_value(&large_program()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (root.path().join("large.lolo"), String::new());
        cache.put_program(&key, &ResolvedEntry::new(schema, Vec::new(), None, orbital_core::read_set::ReadSet::default()));
        let reads = orbital_core::read_set::ReadRecorder::new();
        orbital_core::alloc_meter::set_metering(true);
        let before = orbital_core::alloc_meter::thread_held().live;
        let back = stored_program(&cache, &key, &reads).expect("stored");
        let held = orbital_core::alloc_meter::thread_held().live - before;
        orbital_core::alloc_meter::set_metering(false);
        let mut walk = orbital_core::held::HeldBytes::default();
        walk.serialized(back.schema()).unwrap();
        assert!(walk.bytes() * 3 < held as u64, "control: the serialized length ({}) is far under the heap ({held})", walk.bytes());
        assert_eq!(resolved_entry_bytes(&back), held as u64, "the cache counts what the program holds");
    }

    #[test]
    fn a_resolved_entry_counts_the_lazy_pages_it_holds() {
        let bare = resolved_entry_bytes(&entry_over(None, Vec::new()));
        let kept = orbital_core::alloc_meter::Kept::start();
        let mut with_page = entry_over(None, vec![page("Late", None)]);
        with_page.held = kept.bytes();
        let with_page = resolved_entry_bytes(&with_page);
        assert!(with_page > bare, "a held lazy page is counted: {bare} -> {with_page}");
    }

    #[test]
    fn edge_the_newest_program_stays_though_it_alone_is_over_the_budget() {
        let mut cache = ResolvedCache::default();
        let key = (PathBuf::from("/big.lolo"), String::new());
        insert_within(&mut cache, key.clone(), &resolved_entry(), 0);
        assert!(cache.get(&key).is_some());
    }

    #[test]
    fn control_a_program_a_caller_still_holds_stays_past_the_bound() {
        let mut cache = ResolvedCache::default();
        let held = resolved_entry();
        let one = resolved_entry_bytes(&held);
        insert_within(&mut cache, (PathBuf::from("/held.lolo"), String::new()), &held, one);
        for i in 0..4 {
            insert_within(&mut cache, (PathBuf::from(format!("/p{i}.lolo")), String::new()), &resolved_entry(), one);
        }
        let again = cache.get(&(PathBuf::from("/held.lolo"), String::new())).expect("still held by its caller");
        assert!(std::sync::Arc::ptr_eq(&again, &held));
    }

    fn built(parent: &Path, calls: &Cell<u32>, text: &str) -> anyhow::Result<ResolvedProgram> {
        calls.set(calls.get() + 1);
        let program = ResolvedProgram { dir: scratch_dir_in(parent, "orbital-dev-")? };
        let dir = program.dir.path();
        std::fs::create_dir_all(dir.join("lazy/a"))?;
        std::fs::write(dir.join("program.orb"), text)?;
        std::fs::write(dir.join("program.en.json"), "{}")?;
        std::fs::write(dir.join("lazy/a/child.orb"), "{}")?;
        Ok(program)
    }

    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for entry in walk(dir) {
            let rel = entry.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            out.push((rel, std::fs::read_to_string(&entry).unwrap()));
        }
        out.sort();
        out
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() { out.extend(walk(&p)) } else { out.push(p) }
        }
        out
    }

    #[test]
    fn a_hit_answers_the_built_files_without_building_again() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        let first = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "A")).unwrap();
        let second = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "B")).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(std::fs::read_to_string(second.path()).unwrap(), "A");
        assert_ne!(first.path().parent(), second.path().parent(), "a hit answers its own directory");
        assert_eq!(files(first.dir.path()), files(second.dir.path()));
    }

    #[test]
    fn another_key_builds_again_and_replaces_the_stems_older_entry() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "A")).unwrap();
        cached_resolve(cache.path(), work.path(), "q", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "Q")).unwrap();
        let out = cached_resolve(cache.path(), work.path(), "p", "k2", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "B")).unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(std::fs::read_to_string(out.path()).unwrap(), "B");
        let mut entries: Vec<String> = std::fs::read_dir(cache.path()).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        entries.sort();
        assert_eq!(entries, vec!["p-k2".to_string(), "p-k2.lock".to_string(), "q-k1".to_string(), "q-k1.lock".to_string()], "the stem's older key and its lock go");
    }

    #[test]
    fn a_partly_written_entry_is_never_read() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cache.path().join("p-k1.99.tmp")).unwrap();
        std::fs::write(cache.path().join("p-k1.99.tmp/program.orb"), "PARTIAL").unwrap();
        let calls = Cell::new(0);
        let out = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "A")).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(std::fs::read_to_string(out.path()).unwrap(), "A");
    }

    #[test]
    fn a_failed_build_stores_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let err = cached_resolve(cache.path(), cache.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| anyhow::bail!("resolve failed"));
        assert!(err.is_err());
        assert_eq!(std::fs::read_dir(cache.path()).map(|d| d.count()).unwrap_or(0), 0);
    }

    fn built_reading(parent: &Path, calls: &Cell<u32>, dep: &Path, reads: &orbital_core::read_set::ReadRecorder) -> anyhow::Result<ResolvedProgram> {
        let text = reads.read_to_string(dep)?;
        built(parent, calls, &text)
    }

    #[test]
    fn an_entry_is_reused_until_a_file_its_build_read_changes_and_is_then_rebuilt_in_place() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let (dep, other) = (src.path().join("dep.lolo"), src.path().join("other.lolo"));
        std::fs::write(&dep, "one").unwrap();
        std::fs::write(&other, "x").unwrap();
        let calls = Cell::new(0);
        let run = || cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |reads| built_reading(work.path(), &calls, &dep, reads)).unwrap();
        run();
        std::fs::write(&other, "y").unwrap();
        assert_eq!(std::fs::read_to_string(run().path()).unwrap(), "one", "control: a file the build never read changed");
        assert_eq!(calls.get(), 1);
        std::fs::write(&dep, "two").unwrap();
        assert_eq!(std::fs::read_to_string(run().path()).unwrap(), "two");
        assert_eq!(calls.get(), 2);
        assert_eq!(std::fs::read_to_string(run().path()).unwrap(), "two");
        assert_eq!(calls.get(), 2, "the rebuilt entry is current again");
        assert_eq!(entries_without_locks(cache.path()), vec!["p-k1".to_string()], "one entry, nothing left from the swap");
        std::fs::create_dir_all(cache.path().join("p-k1.abc.old/entry")).unwrap();
        std::fs::create_dir_all(cache.path().join("p-k1.def.tmp")).unwrap();
        std::fs::write(&dep, "three").unwrap();
        run();
        assert_eq!(entries_without_locks(cache.path()), vec!["p-k1".to_string(), "p-k1.def.tmp".to_string()], "a retired entry left by a killed run goes; another run's staging stays");
    }

    #[test]
    fn an_entry_another_run_replaced_while_this_one_read_it_is_a_miss_not_a_failure() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "A")).unwrap();
        let entry = cache.path().join("p-k1");
        std::fs::remove_file(entry.join(READS_FILE)).unwrap();
        let out = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "B")).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(std::fs::read_to_string(out.path()).unwrap(), "B");
        std::fs::remove_file(cache.path().join("p-k1/program.orb")).unwrap();
        let again = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "C")).unwrap();
        assert_eq!((calls.get(), std::fs::read_to_string(again.path()).unwrap()), (3, "C".to_string()));
        let hit = cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "D")).unwrap();
        assert_eq!((calls.get(), std::fs::read_to_string(hit.path()).unwrap()), (3, "C".to_string()), "control: a whole entry hits");
    }

    #[test]
    fn runs_rebuilding_one_stale_entry_at_once_each_answer_their_program() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let dep = src.path().join("dep.lolo");
        std::fs::write(&dep, "one").unwrap();
        let calls = Cell::new(0);
        cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |reads| built_reading(work.path(), &calls, &dep, reads)).unwrap();
        std::fs::write(&dep, "two").unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (cache, work, dep) = (cache.path().to_path_buf(), work.path().to_path_buf(), dep.clone());
                std::thread::spawn(move || {
                    let calls = Cell::new(0);
                    let program = cached_resolve(&cache, &work, "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |reads| built_reading(&work, &calls, &dep, reads)).unwrap();
                    std::fs::read_to_string(program.path()).unwrap()
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), "two");
        }
        assert_eq!(entries_without_locks(cache.path()), vec!["p-k1".to_string()], "one entry is left");
    }

    #[test]
    fn a_hit_counts_its_reads_in_the_open_recording() {
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let dep = src.path().join("dep.lolo");
        std::fs::write(&dep, "one").unwrap();
        let calls = Cell::new(0);
        cached_resolve(cache.path(), work.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |reads| built_reading(work.path(), &calls, &dep, reads)).unwrap();
        let recorder = orbital_core::read_set::ReadRecorder::new();
        recorder.begin();
        cached_resolve(cache.path(), work.path(), "p", "k1", &recorder, |reads| built_reading(work.path(), &calls, &dep, reads)).unwrap();
        let outer = recorder.end();
        assert_eq!(calls.get(), 1);
        assert!(outer.paths().any(|p| p == &dep));
    }

    #[test]
    fn entries_of_one_program_under_two_std_trees_do_not_evict_each_other() {
        let program = Path::new("/a/cli/atoms/std-orb-validate.lolo");
        let live = entry_stem(program, &[PathBuf::from("/live/std")]);
        let scratch = entry_stem(program, &[PathBuf::from("/scratch/std")]);
        assert_ne!(live, scratch);
        assert_eq!(live, entry_stem(program, &[PathBuf::from("/live/std")]));
        assert!(!live.contains('.'), "a staging name is the only one with a dot: {live}");
        let cache = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        cached_resolve(cache.path(), work.path(), &live, "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "L")).unwrap();
        cached_resolve(cache.path(), work.path(), &scratch, "k2", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "S")).unwrap();
        let again = cached_resolve(cache.path(), work.path(), &live, "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(work.path(), &calls, "X")).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(std::fs::read_to_string(again.path()).unwrap(), "L");
    }

    fn entries_without_locks(dir: &Path) -> Vec<String> {
        entries(dir).into_iter().filter(|n| !n.ends_with(".lock")).collect()
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> =
            std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        out.sort();
        out
    }

    fn program_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("{name}.orb"));
        std::fs::write(&path, format!(r#"{{"name":"{name}","version":"1.0.0","orbitals":[]}}"#)).unwrap();
        path
    }

    const POST: &str = r#"{"name":"Post","version":"1.0.0","orbitals":[{"name":"Post","entity":{"name":"PostState","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},"traits":[],"pages":[]}]}"#;
    const SITE: &str = r#"{"name":"site","version":"1.0.0","orbitals":[{"name":"Home","uses":[{"from":"./post.orb","as":"Why"}],"entity":{"name":"HomeState","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},"traits":[],"pages":[]}]}"#;

    fn resolve_file(path: &Path) -> std::sync::Arc<ResolvedEntry> {
        resolved_file(path).unwrap()
    }

    #[test]
    fn a_second_open_of_an_unchanged_guest_resolves_nothing_and_an_edit_of_an_imported_file_resolves_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let path = dir.path().join("site.orb");
        std::fs::write(&path, SITE).unwrap();
        let taken = || RESOLVES_FROM_SOURCE.with(std::cell::Cell::get);
        let first = resolve_file(&path);
        let after_first = taken();
        let again = resolve_file(&path);
        assert!(std::sync::Arc::ptr_eq(&first, &again));
        assert_eq!(taken(), after_first, "an unchanged guest is served from the cache, not resolved");
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        let edited = resolve_file(&path);
        assert!(taken() > after_first, "an edited import invalidates the cached program");
        assert!(!std::sync::Arc::ptr_eq(&first, &edited));
    }

    #[test]
    fn opening_a_lolo_guest_twice_through_the_program_port_resolves_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guest.lolo");
        std::fs::write(&path, "app guest [\n  version: \"1.0.0\",\n]\n\norbital GuestO {\n  entity E [runtime] {\n    id : string!\n  }\n\n  trait T -> E {\n    initial: idle\n\n    state idle {\n      INIT -> idle\n    }\n  }\n}\n").unwrap();
        let taken = || RESOLVES_FROM_SOURCE.with(std::cell::Cell::get);
        let before = taken();
        let (first, _) = crate::commands::program_host::resolved_program(&path).unwrap();
        assert_eq!(taken(), before + 1, "the first open resolves the source");
        let (second, _) = crate::commands::program_host::resolved_program(&path).unwrap();
        assert_eq!(taken(), before + 1, "a second open of the same source lowers and resolves nothing");
        assert_eq!(serde_json::to_value(&first).unwrap(), serde_json::to_value(&second).unwrap());
    }

    #[test]
    fn a_stored_program_whose_files_were_rewritten_with_the_same_content_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = site_with_post(dir.path());
        let resolved = resolve_file(&path);
        let root = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(DerivedLazyCache::in_dir(root.path(), "tool-a"));
        let key = (path.clone(), "settings-a".to_string());
        cache.put_program(&key, &resolved);
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        std::fs::write(&path, SITE).unwrap();
        assert!(stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).is_some(), "the same sources under new stamps are the same program");
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        assert!(stored_program(&cache, &key, &orbital_core::read_set::ReadRecorder::new()).is_none(), "control: changed content is not");
    }

    #[test]
    fn a_second_resolve_of_an_unchanged_program_reuses_the_first() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let path = dir.path().join("site.orb");
        std::fs::write(&path, SITE).unwrap();
        let first = resolve_file(&path);
        assert!(std::sync::Arc::ptr_eq(&first, &resolve_file(&path)));
        assert!(first.reads.paths().any(|f| f.ends_with("post.orb")));
    }

    #[test]
    fn a_changed_direct_import_or_program_resolves_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let path = dir.path().join("site.orb");
        std::fs::write(&path, SITE).unwrap();
        let first = resolve_file(&path);
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        let after_import = resolve_file(&path);
        assert!(!std::sync::Arc::ptr_eq(&first, &after_import));
        std::fs::write(&path, SITE.replace("HomeState", "HomeStateRenamed")).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&after_import, &resolve_file(&path)));
    }

    /// The file path: no JSON hash of the program, the program's own file is in the read set, and a hit is the same shared
    /// entry (never a copy).
    #[test]
    fn a_file_resolved_twice_is_one_shared_entry_until_the_file_or_an_import_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let path = dir.path().join("site.orb");
        std::fs::write(&path, SITE).unwrap();
        let first = resolved_file(&path).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &resolved_file(&path).unwrap()));
        assert!(first.reads.paths().any(|f| f.ends_with("site.orb")), "the program's own file is read-tracked");
        std::fs::write(&path, SITE.replace("HomeState", "HomeStateRenamed")).unwrap();
        let edited = resolved_file(&path).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &edited), "an edit to the program file resolves again");
        assert!(serde_json::to_string(edited.schema()).unwrap().contains("HomeStateRenamed"));
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&edited, &resolved_file(&path).unwrap()), "an edit to an import resolves again");
    }

    fn wide_program(name: &str, orbitals: usize) -> String {
        let orbital = |i: usize| format!(r#"{{"name":"O{i}","entity":{{"name":"S{i}","persistence":"runtime","fields":[{{"name":"id","type":"string","required":true}}]}},"traits":[{{"name":"T{i}","linkedEntity":"S{i}","stateMachine":{{"states":[{{"name":"a","isInitial":true}},{{"name":"b"}}],"events":[{{"key":"GO","name":"Go"}}],"transitions":[{{"from":"a","to":"b","event":"GO","effects":[["set","@entity.id","x"]]}}]}}}}],"pages":[]}}"#);
        format!(r#"{{"name":"{name}","version":"1.0.0","orbitals":[{}]}}"#, (0..orbitals).map(orbital).collect::<Vec<_>>().join(","))
    }

    fn resolved_together(paths: &[PathBuf]) -> Vec<std::sync::Arc<ResolvedEntry>> {
        let start = std::sync::Arc::new(std::sync::Barrier::new(paths.len()));
        let workers: Vec<_> = paths
            .iter()
            .cloned()
            .map(|path| {
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    resolved_file(&path).expect("resolves")
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().expect("worker")).collect()
    }

    #[test]
    fn requests_for_one_program_arriving_together_share_one_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.orb");
        std::fs::write(&path, wide_program("wide", 300)).unwrap();
        let entries = resolved_together(&[path.clone(), path.clone(), path.clone(), path]);
        assert!(entries.iter().all(|e| std::sync::Arc::ptr_eq(e, &entries[0])), "every request got the one resolved entry");
    }

    #[test]
    fn control_different_programs_arriving_together_resolve_on_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one.orb"), dir.path().join("two.orb"));
        std::fs::write(&one, wide_program("one", 50)).unwrap();
        std::fs::write(&two, wide_program("two", 50)).unwrap();
        let entries = resolved_together(&[one, two]);
        assert!(!std::sync::Arc::ptr_eq(&entries[0], &entries[1]));
        assert_eq!((entries[0].schema().name.as_str(), entries[1].schema().name.as_str()), ("one", "two"));
    }

    #[test]
    fn a_resolution_whose_build_time_describe_resolves_another_program_finishes() {
        crate::register_describer_for_tests();
        // The describer resolves behaviors under the working directory only.
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        std::fs::write(dir.path().join("door.orb"), r#"{"name":"Door","version":"1.0.0","orbitals":[{"name":"Door","entity":{"name":"DoorState","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},"traits":[{"name":"DoorLife","linkedEntity":"DoorState","stateMachine":{"states":[{"name":"shut","isInitial":true},{"name":"open"}],"events":[{"key":"OPEN","name":"Open"}],"transitions":[{"from":"shut","to":"open","event":"OPEN","effects":[]}]}}],"pages":[]}]}"#).unwrap();
        let path = dir.path().join("diagram.orb");
        let door = dir.path().join("door.orb").display().to_string();
        std::fs::write(&path, r#"{"name":"diagram","version":"1.0.0","orbitals":[{"name":"Diagram","entity":{"name":"DiagramState","persistence":"runtime","fields":[{"name":"id","type":"string","required":true}]},"traits":[{"name":"Draw","linkedEntity":"DiagramState","stateMachine":{"states":[{"name":"idle","isInitial":true}],"events":[{"key":"INIT","name":"Init"},{"key":"DESCRIBED","name":"Described"}],"transitions":[{"from":"idle","to":"idle","event":"INIT","effects":[["behavior/describe",{"behavior":"DOOR","trait":"DoorLife"},{"emit":{"success":"DESCRIBED"}}]]}]}}],"pages":[]}]}"#.replace("DOOR", &door)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(resolved_file(&worker).map(|entry| serde_json::to_value(entry.schema()).unwrap_or_default()));
        });
        let resolved = rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the resolution finished instead of waiting on its own cache lock")
            .expect("resolves");
        let init = &resolved["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0];
        assert_eq!(init[0], "emit", "the describe was answered at build time: {init}");
        assert_eq!(init[1], "DESCRIBED");
    }

    #[test]
    fn a_resolved_source_is_read_as_it_is_and_not_held_in_the_resolve_cache() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let source = dir.path().join("site.orb");
        std::fs::write(&source, SITE).unwrap();
        let resolved = dir.path().join("site.resolved.orb");
        std::fs::write(&resolved, orbital_compiler::phases::lazy::resolved_json(resolve_file(&source).schema()).unwrap()).unwrap();
        let held = |path: &Path| RESOLVED.lock().unwrap().entries.keys().filter(|(p, _)| p == path).count();
        let entry = resolve_file(&resolved);
        assert!(entry.schema().resolved.is_some(), "the resolved source keeps its stamp");
        assert_eq!(held(&resolved), 0, "a resolved file is its own cache (EXEC-LOAD-1)");
        assert!(!RESOLVED.lock().unwrap().recent.iter().any(|(kept, _)| std::sync::Arc::ptr_eq(kept, &entry)), "nothing else keeps it alive");
    }

    // A server starts no child for it: the child would read the file, store nothing and be answered by reading it again.
    #[test]
    fn a_resolved_file_says_so_before_anything_resolves_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let source = dir.path().join("site.orb");
        std::fs::write(&source, SITE).unwrap();
        let resolved = dir.path().join("site.resolved.orb");
        std::fs::write(&resolved, orbital_compiler::phases::lazy::resolved_json(resolve_file(&source).schema()).unwrap()).unwrap();
        assert!(states_it_is_resolved(&resolved));
        assert!(!states_it_is_resolved(&source), "control: a source still goes to a child");
        assert!(!states_it_is_resolved(&dir.path().join("gone.orb")), "control: a file that cannot be read is reported by its resolution");
    }

    #[test]
    fn control_an_unresolved_source_is_held_in_the_resolve_cache() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let source = dir.path().join("site.orb");
        std::fs::write(&source, SITE).unwrap();
        let held = |path: &Path| RESOLVED.lock().unwrap().entries.keys().filter(|(p, _)| p == path).count();
        drop(resolve_file(&source));
        assert_eq!(held(&source), 1);
    }

    #[test]
    fn a_program_edited_many_times_keeps_one_entry_for_its_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let path = dir.path().join("site.orb");
        let held = |path: &Path| RESOLVED.lock().unwrap().entries.keys().filter(|(p, _)| p == path).count();
        for n in 0..4 {
            std::fs::write(&path, SITE.replace("HomeState", &format!("HomeState{n}"))).unwrap();
            resolve_file(&path);
            assert_eq!(held(&path), 1, "edit {n}");
        }
    }

    #[test]
    fn a_changed_import_two_levels_down_resolves_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.orb"), POST).unwrap();
        let mid = SITE.replace("\"Home\"", "\"Mid\"").replace("HomeState", "MidState").replace("\"name\":\"site\"", "\"name\":\"mid\"");
        std::fs::write(dir.path().join("mid.orb"), mid).unwrap();
        let path = dir.path().join("site.orb");
        std::fs::write(&path, SITE.replace("./post.orb", "./mid.orb")).unwrap();
        let first = resolve_file(&path);
        assert!(first.reads.paths().any(|f| f.ends_with("post.orb")), "the nested import is in the read set");
        assert!(std::sync::Arc::ptr_eq(&first, &resolve_file(&path)), "control: nothing changed");
        std::fs::write(dir.path().join("post.orb"), POST.replace("PostState", "PostStateRenamed")).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &resolve_file(&path)));
    }

    #[test]
    fn a_resolved_program_exists_while_held_and_leaves_nothing_once_dropped() {
        let src = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = program_file(src.path(), "solo");
        let schema = orbital_compiler::parse_file(&path).unwrap();
        let resolved = resolve_schema_into(tmp.path(), schema, &path, &orbital_core::read_set::ReadRecorder::new()).unwrap();
        assert!(resolved.path().is_file(), "control: the program is on disk while the run holds it");
        let held = entries(tmp.path());
        assert_eq!(held.len(), 1);
        assert!(held[0].starts_with("orbital-dev-"), "{held:?}");
        drop(resolved);
        assert!(entries(tmp.path()).is_empty(), "nothing left behind: {:?}", entries(tmp.path()));
    }

    #[test]
    fn a_cached_hit_and_a_cached_miss_both_leave_nothing_once_dropped() {
        let cache = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        let miss = cached_resolve(cache.path(), tmp.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(tmp.path(), &calls, "A")).unwrap();
        let hit = cached_resolve(cache.path(), tmp.path(), "p", "k1", &orbital_core::read_set::ReadRecorder::new(), |_| built(tmp.path(), &calls, "B")).unwrap();
        assert_eq!(calls.get(), 1);
        assert!(hit.dir.path().file_name().unwrap().to_string_lossy().starts_with("orbital-cmd-"));
        assert_eq!(entries(tmp.path()).len(), 2, "control: both runs hold their directory");
        drop((miss, hit));
        assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
        assert_eq!(entries_without_locks(cache.path()), vec!["p-k1".to_string()], "the cache entry stays");
    }

    #[test]
    fn a_failed_resolve_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let path = program_file(src.path(), "ok");
        let schema = orbital_compiler::parse_file(&path).unwrap();
        let missing = tmp.path().join("no-such-parent");
        assert!(resolve_schema_into(&missing, schema, &path, &orbital_core::read_set::ReadRecorder::new()).is_err());
        assert!(entries(tmp.path()).is_empty());
    }

    #[test]
    fn parallel_resolves_each_answer_their_own_program_in_their_own_directory() {
        let src = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let name = format!("prog{i}");
                let path = program_file(src.path(), &name);
                let parent = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    let schema = orbital_compiler::parse_file(&path).unwrap();
                    let resolved = resolve_schema_into(&parent, schema, &path, &orbital_core::read_set::ReadRecorder::new()).unwrap();
                    let text = std::fs::read_to_string(resolved.path()).unwrap();
                    (name, text, resolved)
                })
            })
            .collect();
        let done: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let mut dirs = std::collections::BTreeSet::new();
        for (name, text, resolved) in &done {
            assert!(text.contains(&format!("\"name\":\"{name}\"")), "{name} read {text}");
            assert!(dirs.insert(resolved.path()), "two runs share {}", resolved.path().display());
        }
        assert_eq!(entries(tmp.path()).len(), 16);
        drop(done);
        assert!(entries(tmp.path()).is_empty());
    }
}

#[cfg(test)]
mod toolchain_key_tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn the_toolchain_key_is_the_same_for_the_same_compiler_code_and_changes_for_new_code() {
        let digest = |code: &str| {
            let mut hasher = sha2::Sha256::new();
            feed_toolchain_with(&mut hasher, code).expect("the language data is installed");
            hasher.finalize()
        };
        assert_eq!(digest("aaa"), digest("aaa"), "a rebuild with unchanged compiler code keeps the cache");
        assert_ne!(digest("aaa"), digest("bbb"), "new compiler code misses the old entries");
    }
}

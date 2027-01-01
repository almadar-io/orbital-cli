//! Loaders for project-supplied patterns, services registry, and component
//! mappings consumed by the validate/compile commands.

/// Load extra patterns from a patterns.json file.
///
/// If `explicit_path` is provided, load from that path.
/// Otherwise, auto-discover patterns.json adjacent to the schema file or in parent directories.
pub(crate) fn load_extra_patterns(
    schema_path: &std::path::Path,
    explicit_path: Option<&std::path::Path>,
    reads: &orbital_core::read_set::ReadRecorder,
) -> Option<orbital_compiler::ExtraPatterns> {
    use std::collections::{HashMap, HashSet};

    let patterns_path = if let Some(p) = explicit_path {
        reads.note(p);
        if p.exists() {
            p.to_path_buf()
        } else {
            eprintln!("Warning: patterns file not found: {}", p.display());
            reads.note_unrepeatable("a patterns file that was not read");
            return None;
        }
    } else {
        // Auto-discover: look for patterns.json adjacent to schema, then parent dirs
        let schema_dir = schema_path.parent()?;
        let candidates = [
            schema_dir.join("patterns.json"),
            schema_dir.join("design-system/patterns.json"),
        ];
        candidates.into_iter().inspect(|p| reads.note(p)).find(|p| p.exists())?
    };

    // Read and parse patterns.json
    let content = match std::fs::read_to_string(&patterns_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Warning: could not read {}: {}", patterns_path.display(), e);
            reads.note_unrepeatable("a patterns file that was not read");
            return None;
        }
    };

    let json: serde_json::Value = match orbital_core::json_value::from_json_str(&content) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "Warning: invalid JSON in {}: {}",
                patterns_path.display(),
                e
            );
            reads.note_unrepeatable("a patterns file that was not read");
            return None;
        }
    };

    // Parse into ExtraPatterns
    let mut types = HashSet::new();
    let mut props_schema: HashMap<String, HashSet<String>> = HashMap::new();

    if let Some(patterns) = json.get("patterns").and_then(|v| v.as_object()) {
        for (pattern_name, pattern_def) in patterns {
            types.insert(pattern_name.clone());
            // Support both formats:
            // 1. "props": [{ "name": "propName" }]  (legacy array format)
            // 2. "propsSchema": { "propName": { "types": [...] } }  (sync tool format)
            if let Some(props) = pattern_def.get("props").and_then(|v| v.as_array()) {
                let prop_names: HashSet<String> = props
                    .iter()
                    .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect();
                props_schema.insert(pattern_name.clone(), prop_names);
            } else if let Some(schema) = pattern_def.get("propsSchema").and_then(|v| v.as_object())
            {
                let prop_names: HashSet<String> = schema.keys().cloned().collect();
                props_schema.insert(pattern_name.clone(), prop_names);
            }
        }
    }

    if types.is_empty() {
        return None;
    }

    tracing::debug!(target: orbital_core::logging::ns::CLI, patterns = types.len(), from = %patterns_path.display(), "extra patterns");

    Some(orbital_compiler::ExtraPatterns {
        types,
        props_schema,
    })
}

/// The one language-data preflight every compiler-backed command runs first:
/// the pattern vocabulary (installed `@almadar/core`) and the operator table
/// (installed `@almadar/std`), so a missing or incompatible install surfaces
/// as a structured error before any phase reads it.
pub(crate) fn require_language_data() -> anyhow::Result<()> {
    ensure_language_ready().map_err(|e| anyhow::anyhow!("{}: {e}", e.code()))
}

/// The language preflight. Read-only: it never installs or updates anything —
/// setting the user store up belongs to the explicit `orb update` / `orb add`.
/// A failure carries its typed code and the fix.
pub(crate) fn ensure_language_ready() -> Result<(), orbital_core::language_data::LanguageDataError>
{
    orbital_core::language_data::preflight().inspect_err(|e| {
        eprintln!(
            "orb: {} — fix: run `orb update --global` (or `orb update` in a project)",
            e.code()
        );
    })
}

/// Load the services registry. Returns both validation projections (action
/// names + per-action param contracts) parsed from ONE source, so they can
/// never drift: `--services <path>` when given, else the installed
/// `@almadar/core`'s registry.
pub(crate) fn load_services_registry(
    explicit_path: Option<&std::path::Path>,
) -> anyhow::Result<orbital_compiler::embedded::ServiceRegistryData> {
    require_language_data()?;
    let Some(path) = explicit_path else {
        let installed = orbital_compiler::embedded::baked_service_registry().clone();
        tracing::debug!(target: orbital_core::logging::ns::CLI, services = installed.actions.len(), "services of the installed @almadar/core");
        return Ok(installed);
    };
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("could not read services registry {}: {e}", path.display()))?;
    let data = orbital_compiler::embedded::parse_service_registry_data(&content)
        .map_err(|e| anyhow::anyhow!("invalid JSON in {}: {e}", path.display()))?;
    tracing::debug!(target: orbital_core::logging::ns::CLI, services = data.actions.len(), from = %path.display(), "services");
    Ok(data)
}

/// The project's `patterns.json` (the explicit path, else beside the schema or
/// in its `design-system/`), sent to the TypeScript shell as `projectPatterns`.
pub(crate) fn load_project_patterns(
    schema_path: &std::path::Path,
    explicit_path: Option<&std::path::Path>,
) -> Option<serde_json::Value> {
    let patterns_path = match explicit_path {
        Some(p) if p.exists() => p.to_path_buf(),
        Some(_) => return None,
        None => {
            let schema_dir = schema_path.parent()?;
            [
                schema_dir.join("patterns.json"),
                schema_dir.join("design-system/patterns.json"),
            ]
            .into_iter()
            .find(|p| p.exists())?
        }
    };
    let content = std::fs::read_to_string(&patterns_path).ok()?;
    let json: serde_json::Value = orbital_core::json_value::from_json_str(&content).ok()?;
    let count = json
        .get("patterns")
        .and_then(|v| v.as_object())
        .map_or(0, |p| p.len());
    if count == 0 {
        return None;
    }
    tracing::debug!(target: orbital_core::logging::ns::CLI, mappings = count, from = %patterns_path.display(), "project component mappings");
    Some(json)
}

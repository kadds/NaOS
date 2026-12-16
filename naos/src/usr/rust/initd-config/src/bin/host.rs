use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use initd_config::{Manifest, SystemProtocolCatalog};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("initd-config-host: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut manifest_paths = Vec::new();
    let mut modules = BTreeMap::new();
    let mut system_root = None;
    let mut output_path = None;
    let mut args = env::args_os().skip(1);
    while let Some(argument) = args.next() {
        let value = args.next().ok_or_else(usage)?;
        match argument.to_str() {
            Some("--manifest") => manifest_paths.push(PathBuf::from(value)),
            Some("--output") if output_path.is_none() => output_path = Some(PathBuf::from(value)),
            Some("--output") => return Err("--output may be specified only once".into()),
            Some("--module") => {
                let value = value.to_str().ok_or_else(usage)?;
                let (token, path) = value.split_once('=').ok_or_else(usage)?;
                if token.is_empty() || path.is_empty() {
                    return Err(usage());
                }
                if modules
                    .insert(token.to_owned(), PathBuf::from(path))
                    .is_some()
                {
                    return Err(format!("duplicate module mapping for token `{token}`"));
                }
            }
            Some("--system-root") if system_root.is_none() => {
                system_root = Some(PathBuf::from(value))
            }
            Some("--system-root") => return Err("--system-root may be specified only once".into()),
            _ => return Err(usage()),
        }
    }

    if manifest_paths.is_empty() {
        return Err(usage());
    }
    let system_root = system_root.ok_or_else(usage)?;
    let merged_source = merge_manifests(&manifest_paths)?;
    let manifest =
        Manifest::parse(merged_source.as_bytes()).map_err(|error| format_config_error(&error))?;
    let validated = manifest
        .validate(&SystemProtocolCatalog)
        .map_err(|error| format_config_error(&error))?;

    let mut sealed_image_paths = BTreeMap::new();
    let mut sealed_image_bytes = 0u64;
    for module in &validated.manifest.boot.required_modules {
        let path = modules
            .get(module)
            .ok_or_else(|| format!("missing module mapping for token `{module}`"))?;
        require_file(path, &format!("required module `{module}`"))?;
    }
    for module in &validated.manifest.boot.library_modules {
        let path = modules
            .get(module)
            .ok_or_else(|| format!("missing module mapping for library token `{module}`"))?;
        require_file(path, &format!("boot library `{module}`"))?;
    }
    for service in &validated.manifest.services {
        if let Some(module) = &service.image.module {
            let path = modules
                .get(module)
                .ok_or_else(|| format!("missing module mapping for token `{module}`"))?;
            require_file(
                path,
                &format!("service `{}` module `{module}`", service.name),
            )?;
        }
        if let Some(path) = &service.image.path {
            add_sealed_image(
                &system_root,
                path,
                &format!("service `{}` image", service.name),
                &mut sealed_image_paths,
                &mut sealed_image_bytes,
            )?;
        }
    }
    if let Some(session) = &validated.manifest.session {
        add_sealed_image(
            &system_root,
            &session.shell.path,
            "session shell image",
            &mut sealed_image_paths,
            &mut sealed_image_bytes,
        )?;

        match fs::metadata(system_root.join("etc/init.sh")) {
            Ok(metadata) if metadata.is_file() => {
                let hook_path = system_root.join("bin/sh");
                match fs::metadata(&hook_path) {
                    Ok(metadata) if metadata.is_file() => {
                        // The shell is only an optional hook interpreter. It
                        // may be sealed at runtime when the image budget has
                        // room, but it must not make the required boot image
                        // set exceed that budget.
                        require_file(&hook_path, "session hook shell image")?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!(
                            "cannot inspect session hook shell {}: {error}",
                            hook_path.display()
                        ));
                    }
                }
            }
            Ok(_) => return Err("session hook /etc/init.sh is not a file".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect session hook {}: {error}",
                    system_root.join("etc/init.sh").display()
                ));
            }
        }
    }

    if let Some(path) = output_path {
        fs::write(&path, &merged_source)
            .map_err(|error| format!("cannot write merged manifest {}: {error}", path.display()))?;
    }

    println!(
        "validated {} services ({} early, {} system)",
        validated.manifest.services.len(),
        validated
            .manifest
            .services
            .iter()
            .filter(|service| matches!(service.phase, initd_config::PhaseValue::Early))
            .count(),
        validated
            .manifest
            .services
            .iter()
            .filter(|service| matches!(service.phase, initd_config::PhaseValue::System))
            .count(),
    );
    Ok(())
}

fn merge_manifests(paths: &[PathBuf]) -> Result<String, String> {
    if let [path] = paths {
        return fs::read_to_string(path)
            .map_err(|error| format!("cannot read manifest {}: {error}", path.display()));
    }
    let mut merged = toml::map::Map::new();
    let mut external_sources = BTreeMap::<String, PathBuf>::new();
    let mut service_sources = BTreeMap::<String, PathBuf>::new();
    let mut boot_sources = BTreeMap::<String, PathBuf>::new();
    let mut seen_session: Option<PathBuf> = None;

    for path in paths {
        let source = fs::read_to_string(path)
            .map_err(|error| format!("cannot read manifest {}: {error}", path.display()))?;
        let value: toml::Value = toml::from_str(&source).map_err(|error| {
            let location = error
                .span()
                .map(|span| {
                    let prefix = &source[..span.start];
                    format!(
                        " at {}:{}",
                        prefix.bytes().filter(|byte| *byte == b'\n').count() + 1,
                        prefix.rsplit('\n').next().map_or(0, str::len) + 1
                    )
                })
                .unwrap_or_default();
            format!("invalid manifest {}{location}: {error}", path.display())
        })?;
        let mut fragment = value
            .as_table()
            .cloned()
            .ok_or_else(|| format!("manifest {} must contain a TOML table", path.display()))?;
        if !fragment.contains_key("version") {
            return Err(format!(
                "manifest {} must explicitly declare version",
                path.display()
            ));
        }

        if let Some(value) = fragment.remove("externals") {
            let entries = value
                .as_array()
                .ok_or_else(|| format!("externals in {} must be an array", path.display()))?;
            let target = merged
                .entry("externals")
                .or_insert_with(|| toml::Value::Array(Vec::new()));
            let target = target
                .as_array_mut()
                .ok_or_else(|| "internal merge type mismatch for externals".to_string())?;
            for entry in entries {
                let uri = entry
                    .get("uri")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        format!("external in {} must define a string uri", path.display())
                    })?;
                if let Some(first) = external_sources.get(uri) {
                    return Err(format!(
                        "duplicate external `{uri}` in {} (first defined in {})",
                        path.display(),
                        first.display()
                    ));
                }
                external_sources.insert(uri.to_owned(), path.clone());
                target.push(entry.clone());
            }
        }

        if let Some(value) = fragment.remove("services") {
            let entries = value
                .as_array()
                .ok_or_else(|| format!("services in {} must be an array", path.display()))?;
            let target = merged
                .entry("services")
                .or_insert_with(|| toml::Value::Array(Vec::new()));
            let target = target
                .as_array_mut()
                .ok_or_else(|| "internal merge type mismatch for services".to_string())?;
            for entry in entries {
                let name = entry
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        format!("service in {} must define a string name", path.display())
                    })?;
                if let Some(first) = service_sources.get(name) {
                    return Err(format!(
                        "duplicate service `{name}` in {} (first defined in {})",
                        path.display(),
                        first.display()
                    ));
                }
                service_sources.insert(name.to_owned(), path.clone());
                target.push(entry.clone());
            }
        }

        if let Some(value) = fragment.remove("boot") {
            let values = value
                .as_table()
                .ok_or_else(|| format!("boot in {} must be a table", path.display()))?;
            let target = merged
                .entry("boot")
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            let target = target
                .as_table_mut()
                .ok_or_else(|| "internal merge type mismatch for boot".to_string())?;
            for (key, value) in values {
                if let Some(first) = boot_sources.get(key) {
                    return Err(format!(
                        "duplicate boot.{key} in {} (first defined in {})",
                        path.display(),
                        first.display()
                    ));
                }
                boot_sources.insert(key.clone(), path.clone());
                target.insert(key.clone(), value.clone());
            }
        }

        if let Some(value) = fragment.remove("session") {
            if let Some(first) = &seen_session {
                return Err(format!(
                    "duplicate session definition in {} (first defined in {})",
                    path.display(),
                    first.display()
                ));
            }
            seen_session = Some(path.clone());
            merged.insert("session".into(), value);
        }

        for (key, value) in fragment {
            if key == "version" {
                if let Some(previous) = merged.get(&key) {
                    if previous != &value {
                        return Err(format!("manifest version differs in {}", path.display()));
                    }
                } else {
                    merged.insert(key, value);
                }
            } else if merged.insert(key.clone(), value).is_some() {
                return Err(format!(
                    "duplicate top-level `{key}` definition in {}",
                    path.display()
                ));
            }
        }
    }
    toml::to_string(&merged).map_err(|error| format!("cannot encode merged manifest: {error}"))
}

fn require_file(path: &Path, label: &str) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(format!("{label} is not a file: {}", path.display())),
        Err(error) => Err(format!("{label} is missing at {}: {error}", path.display())),
    }
}

fn add_sealed_image(
    root: &Path,
    absolute_path: &str,
    label: &str,
    seen: &mut BTreeMap<String, ()>,
    total: &mut u64,
) -> Result<(), String> {
    if seen.contains_key(absolute_path) {
        return Ok(());
    }
    let relative = absolute_path.strip_prefix('/').unwrap_or(absolute_path);
    let path = root.join(relative);
    let metadata = fs::metadata(&path)
        .map_err(|error| format!("{label} is missing at {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{label} is not a file: {}", path.display()));
    }
    *total = total
        .checked_add(metadata.len())
        .filter(|size| *size <= initd_config::MAX_SEALED_IMAGES_BYTES)
        .ok_or_else(|| {
            format!(
                "sealed system images exceed {} bytes",
                initd_config::MAX_SEALED_IMAGES_BYTES
            )
        })?;
    seen.insert(absolute_path.to_owned(), ());
    Ok(())
}

fn format_config_error(error: &initd_config::ConfigError) -> String {
    match (error.line, error.column) {
        (Some(line), Some(column)) => {
            format!("{} ({}:{line}:{column})", error.message, error.field)
        }
        _ => format!("{} ({})", error.message, error.field),
    }
}

fn usage() -> String {
    "usage: initd-config-host --manifest FILE [--manifest FILE ...] [--output FILE] --module TOKEN=PATH... --system-root DIR".into()
}

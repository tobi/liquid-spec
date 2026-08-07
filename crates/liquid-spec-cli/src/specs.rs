use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use zip::ZipArchive;

const REFERENCE_ADAPTER: &str = "examples/liquid_ruby_jsonrpc_v2.rb";
const MAX_ARCHIVE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 20_000;

static OPERATION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn operation_id() -> u64 {
    OPERATION_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Download and atomically install the acceptance corpus and Ruby reference
/// adapter into the same data root used by runtime lookup.
///
/// The GitHub workflow publishes `liquid-spec-corpus.zip` (a flat archive
/// containing `specs/` + `examples/liquid_ruby_jsonrpc_v2.rb`) as a workflow
/// artifact and, on tags, as `releases/latest/download/liquid-spec-corpus.zip`.
/// `cargo` lazily downloads that corpus on first `tools specs get`; if the
/// corpus artifact is unavailable the download falls back to the full GitHub
/// source archive.
pub fn get(repository: &str, branch: &str) -> Result<()> {
    let destination = crate::config::user_data_root()?;
    // Allow explicit corpus URL overrides for mirrors or offline testing.
    if let Some(url) =
        std::env::var_os("LIQUID_SPEC_CORPUS_URL").map(|v| v.to_string_lossy().into_owned())
    {
        if download_and_install(&url, &destination).is_ok() {
            return Ok(());
        }
        eprintln!("Corpus URL {url} failed, falling back to GitHub archive...");
    }
    // Prefer the lean corpus artifact produced by the GitHub workflow.
    for url in corpus_urls(repository, branch) {
        if url.contains("liquid-spec-corpus.zip") {
            println!("Trying corpus {url}");
            if download_and_install(&url, &destination).is_ok() {
                return Ok(());
            }
            eprintln!("Corpus artifact not available at {url}, trying source archive...");
        }
    }
    let url = archive_url(repository, branch)?;
    download_and_install(&url, &destination)
}

fn download_and_install(url: &str, destination: &Path) -> Result<()> {
    println!("Downloading {url}");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_mins(2))
        .user_agent("liquid-spec/2")
        .build()
        .context("build GitHub HTTP client")?;
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("download {url}"))?
        .error_for_status()
        .with_context(|| format!("GitHub returned an error for {url}"))?;
    if response.content_length().is_some_and(|length| length > MAX_ARCHIVE_BYTES) {
        bail!("archive exceeds the {} MiB safety limit", MAX_ARCHIVE_BYTES / (1024 * 1024));
    }
    let mut bytes = Vec::new();
    response.take(MAX_ARCHIVE_BYTES + 1).read_to_end(&mut bytes).context("read archive")?;
    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        bail!("archive exceeds the {} MiB safety limit", MAX_ARCHIVE_BYTES / (1024 * 1024));
    }
    install_archive_bytes(&bytes, destination)?;
    println!("Installed specs and reference adapter to {}", destination.display());
    Ok(())
}

fn corpus_urls(repository: &str, branch: &str) -> Vec<String> {
    // Workflow artifact path (available via releases on tags / latest).
    // Supports both `latest` and branch-specific release naming.
    vec![
        format!("https://github.com/{repository}/releases/latest/download/liquid-spec-corpus.zip"),
        format!(
            "https://github.com/{repository}/releases/download/{branch}/liquid-spec-corpus.zip"
        ),
    ]
}

fn archive_url(repository: &str, branch: &str) -> Result<String> {
    let mut parts = repository.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty()
        || name.is_empty()
        || parts.next().is_some()
        || repository.chars().any(|character| character.is_control() || "?#".contains(character))
    {
        bail!("repository must look like owner/name, got {repository:?}");
    }
    if branch.is_empty()
        || branch.chars().any(|character| character.is_control() || "?#".contains(character))
    {
        bail!("branch must be a non-empty Git ref without URL control characters");
    }
    Ok(format!("https://github.com/{repository}/archive/refs/heads/{branch}.zip"))
}

/// Validate and install a ZIP archive. This is intentionally separate from
/// HTTP so tests can provide an in-memory archive and a failed download never
/// touches an existing installation.
pub fn install_archive_bytes(bytes: &[u8], destination: &Path) -> Result<()> {
    let parent = destination.parent().context("data destination has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create data parent {}", parent.display()))?;

    let staging =
        parent.join(format!(".liquid-spec-download-{}-{}", std::process::id(), operation_id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .with_context(|| format!("remove stale staging directory {}", staging.display()))?;
    }
    fs::create_dir(&staging)
        .with_context(|| format!("create staging directory {}", staging.display()))?;

    let result = extract_payload(bytes, &staging).and_then(|_| {
        validate_payload(&staging)?;
        replace_installation(&staging, destination)
    });
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn extract_payload(bytes: &[u8], staging: &Path) -> Result<()> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("read ZIP archive")?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("archive contains more than {MAX_ARCHIVE_ENTRIES} entries");
    }
    let mut saw_root = None::<String>;
    let mut saw_specs = false;
    let mut saw_adapter = false;
    let mut uncompressed_bytes = 0_u64;

    // Detect archive layout: GitHub source archives have a top-level directory
    // (e.g. `liquid-spec-rs-main/specs/...`), while the workflow's
    // `liquid-spec-corpus.zip` is flat (`specs/...`). We handle both lazily.
    let mut has_top_level = false;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).context("read ZIP entry")?;
        let comps = safe_components(Path::new(entry.name()))?;
        if comps.first().is_some_and(|c| c == "specs" || c == "examples") {
            has_top_level = false;
            break;
        }
        if !comps.is_empty() {
            has_top_level = true;
            break;
        }
    }

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).context("read ZIP entry")?;
        let name = entry.name().to_owned();
        let path = Path::new(&name);
        let components = safe_components(path)?;
        let relative_components: Vec<String> = if has_top_level {
            let Some((root, relative)) = components.split_first() else { continue };
            if let Some(expected) = &saw_root {
                if expected != root {
                    bail!("archive contains multiple top-level roots");
                }
            } else {
                saw_root = Some(root.clone());
            }
            if relative.is_empty() {
                continue;
            }
            relative.to_vec()
        } else {
            // Flat corpus zip: `specs/...` is already relative.
            components
        };
        if relative_components.is_empty() {
            continue;
        }
        let relative_path = relative_components.iter().collect::<std::path::PathBuf>();
        let selected =
            relative_path.starts_with("specs") || relative_path == Path::new(REFERENCE_ADAPTER);
        if !selected {
            continue;
        }
        if relative_path.starts_with("specs") {
            saw_specs = true;
        }
        if relative_path == Path::new(REFERENCE_ADAPTER) {
            saw_adapter = true;
        }
        let entry_kind = entry.unix_mode().map(|mode| mode & 0o170000);
        let is_directory = entry.is_dir();
        let is_regular = entry.is_file();
        if let Some(kind) = entry_kind {
            let expected = if is_directory { 0o040000 } else { 0o100000 };
            if kind != expected {
                bail!("archive contains unsupported entry type at {name}");
            }
        }
        if !is_directory && !is_regular {
            bail!("archive contains unsupported entry type at {name}");
        }
        let target = staging.join(&relative_path);
        if is_directory {
            fs::create_dir_all(&target)
                .with_context(|| format!("create extracted directory {}", target.display()))?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create extracted parent {}", parent.display()))?;
            }
            let remaining = MAX_UNCOMPRESSED_BYTES - uncompressed_bytes;
            let mut limited = (&mut entry).take(remaining + 1);
            let mut content = Vec::new();
            limited
                .read_to_end(&mut content)
                .with_context(|| format!("read extracted file {name}"))?;
            if content.len() as u64 > remaining {
                bail!(
                    "archive expands beyond the {} MiB safety limit",
                    MAX_UNCOMPRESSED_BYTES / (1024 * 1024)
                );
            }
            uncompressed_bytes += content.len() as u64;
            fs::write(&target, content)
                .with_context(|| format!("write extracted file {}", target.display()))?;
        }
    }
    if !saw_specs || !saw_adapter {
        bail!("archive does not contain both specs/ and {REFERENCE_ADAPTER}");
    }
    Ok(())
}

fn safe_components(path: &Path) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => result.push(value.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                bail!("archive contains unsafe path {}", path.display())
            }
        }
    }
    Ok(result)
}

fn validate_payload(staging: &Path) -> Result<()> {
    let specs = staging.join("specs");
    let adapter = staging.join(REFERENCE_ADAPTER);
    if !specs.is_dir() || !adapter.is_file() {
        bail!("downloaded archive failed payload validation");
    }
    Ok(())
}

fn replace_installation(staging: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)
        .with_context(|| format!("create data root {}", destination.display()))?;
    let destination_specs = destination.join("specs");
    let destination_adapter = destination.join(REFERENCE_ADAPTER);
    let destination_examples = destination.join("examples");
    fs::create_dir_all(&destination_examples)
        .with_context(|| format!("create examples directory {}", destination_examples.display()))?;

    let operation = operation_id();
    let backup_specs =
        destination.join(format!(".liquid-spec-specs-backup-{}-{}", std::process::id(), operation));
    let backup_adapter = destination.join(format!(
        ".liquid-spec-adapter-backup-{}-{}",
        std::process::id(),
        operation
    ));
    for backup in [&backup_specs, &backup_adapter] {
        if backup.exists() {
            if backup.is_dir() { fs::remove_dir_all(backup) } else { fs::remove_file(backup) }
                .with_context(|| format!("remove old backup {}", backup.display()))?;
        }
    }

    let staging_specs = staging.join("specs");
    let staging_adapter = staging.join(REFERENCE_ADAPTER);
    let had_specs = destination_specs.exists();
    let had_adapter = destination_adapter.exists();
    if had_specs {
        fs::rename(&destination_specs, &backup_specs)
            .with_context(|| format!("stage existing specs {}", destination_specs.display()))?;
    }
    if had_adapter && let Err(error) = fs::rename(&destination_adapter, &backup_adapter) {
        if had_specs {
            let _ = fs::rename(&backup_specs, &destination_specs);
        }
        return Err(error)
            .with_context(|| format!("stage existing adapter {}", destination_adapter.display()));
    }

    if let Err(error) = fs::rename(&staging_specs, &destination_specs) {
        if had_specs {
            let _ = fs::rename(&backup_specs, &destination_specs);
        }
        if had_adapter {
            let _ = fs::rename(&backup_adapter, &destination_adapter);
        }
        return Err(error)
            .with_context(|| format!("activate specs {}", destination_specs.display()));
    }
    if let Err(error) = fs::rename(&staging_adapter, &destination_adapter) {
        let _ = fs::remove_dir_all(&destination_specs);
        if had_specs {
            let _ = fs::rename(&backup_specs, &destination_specs);
        }
        if had_adapter {
            let _ = fs::rename(&backup_adapter, &destination_adapter);
        }
        return Err(error).with_context(|| {
            format!("activate reference adapter {}", destination_adapter.display())
        });
    }

    if had_specs {
        let _ = fs::remove_dir_all(&backup_specs);
    }
    if had_adapter {
        let _ = fs::remove_file(&backup_adapter);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::{SimpleFileOptions, ZipWriter};

    fn archive(include_adapter: bool) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().unix_permissions(0o644);
        writer.start_file("liquid-spec-rs-main/specs/basics/suite.yml", options).unwrap();
        writer.write_all(b"name: basics\n").unwrap();
        if include_adapter {
            writer
                .start_file("liquid-spec-rs-main/examples/liquid_ruby_jsonrpc_v2.rb", options)
                .unwrap();
            writer.write_all(b"#!/usr/bin/env ruby\n").unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn installs_valid_archive_without_network() {
        let parent = std::env::temp_dir().join(format!(
            "liquid-spec-get-test-{}-{}",
            std::process::id(),
            operation_id()
        ));
        let root = parent.join("data");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("keep.txt"), b"unrelated data").unwrap();
        install_archive_bytes(&archive(true), &root).unwrap();
        assert!(root.join("specs/basics/suite.yml").is_file());
        assert!(root.join(REFERENCE_ADAPTER).is_file());
        assert_eq!(fs::read(root.join("keep.txt")).unwrap(), b"unrelated data");
        assert!(!fs::read_dir(&parent).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().starts_with(".liquid-spec-download-")
        }));
        let _ = fs::remove_dir_all(parent);
    }

    #[test]
    fn invalid_archive_preserves_existing_installation() {
        let parent = std::env::temp_dir().join(format!(
            "liquid-spec-get-invalid-{}-{}",
            std::process::id(),
            operation_id()
        ));
        let root = parent.join("data");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(root.join("specs")).unwrap();
        fs::create_dir_all(root.join("examples")).unwrap();
        fs::write(root.join("specs/marker"), b"old").unwrap();
        fs::write(root.join(REFERENCE_ADAPTER), b"old adapter").unwrap();
        assert!(install_archive_bytes(&archive(false), &root).is_err());
        assert_eq!(fs::read(root.join("specs/marker")).unwrap(), b"old");
        assert_eq!(fs::read(root.join(REFERENCE_ADAPTER)).unwrap(), b"old adapter");
        let _ = fs::remove_dir_all(parent);
    }
}

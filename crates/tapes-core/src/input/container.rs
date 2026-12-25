//! Directory, plain-file, and native export-manifest container scanning.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::model::ByteSpan;

use super::budget::{Budget, BudgetedSourceReader};
use super::citations::read_associated_report;
use super::normalize::{detect_container_mapping_format, is_chatgpt_exporter_json_filename};
use super::scanner::{record_to_occurrence, scan_reader};
use super::{
    exporter, metadata_revision, sha256_hex, AssociatedReport, InputFormat, InputOccurrence,
    InputOptions, MAX_DEPTH, MAX_MEMBERS,
};

pub(super) const MAX_MEMBER_NAME_BYTES: usize = 4 * 1024;
pub(super) const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct DirectoryMember {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) size: u64,
    pub(super) revision: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ManifestSelection {
    pub(super) conversation_members: Vec<String>,
    pub(super) library_metadata_members: Vec<String>,
    pub(super) library_content_members: Vec<String>,
    expected_sizes: HashMap<String, u64>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct LibraryAssociation {
    pub(super) file_id: Option<String>,
    pub(super) backing: Option<String>,
    pub(super) originating: Option<String>,
    pub(super) origin_message: Option<String>,
}

fn discover_directory(root: &Path) -> Result<Vec<DirectoryMember>> {
    let mut members = Vec::new();
    let mut names = HashSet::new();
    discover_directory_inner(root, root, 0, &mut members, &mut names)?;
    members.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(members)
}

fn discover_directory_inner(
    root: &Path,
    directory: &Path,
    depth: usize,
    members: &mut Vec<DirectoryMember>,
    names: &mut HashSet<String>,
) -> Result<()> {
    if depth > MAX_DEPTH {
        bail!("supplied input directory exceeds the structural depth bound of {MAX_DEPTH}");
    }
    for entry in fs::read_dir(directory)
        .with_context(|| format!("read input directory {}", directory.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            bail!(
                "supplied input directory contains a symlink: {}",
                path.display()
            );
        }
        if kind.is_dir() {
            discover_directory_inner(root, &path, depth + 1, members, names)?;
            continue;
        }
        if !kind.is_file() {
            bail!(
                "supplied input directory contains a non-regular member: {}",
                path.display()
            );
        }
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("locate directory member {}", path.display()))?;
        let relative = relative.to_str().ok_or_else(|| {
            anyhow!(
                "supplied input directory member is not valid UTF-8: {}",
                path.display()
            )
        })?;
        let name = normalize_member_name(relative)?;
        if !names.insert(name.clone()) {
            bail!("supplied input directory has duplicate normalized member {name}");
        }
        if members.len() >= MAX_MEMBERS {
            bail!(
                "supplied input directory has more than {MAX_MEMBERS} members; discovery stopped before reading bodies"
            );
        }
        let metadata = fs::metadata(&path)?;
        members.push(DirectoryMember {
            name,
            path,
            size: metadata.len(),
            revision: metadata_revision(&metadata),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_directory(
    path: &Path,
    options: &InputOptions,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    associated_reports: &mut Vec<AssociatedReport>,
    observation_parts: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
) -> Result<()> {
    let members = discover_directory(path)?;
    budget.add_members(members.len())?;
    for member in &members {
        if !budget.reserve_resident(
            member.name.len() as u64 + member.path.to_string_lossy().len() as u64 + 64,
        ) {
            bail!("supplied input directory member index exceeds the resident-byte budget");
        }
        observation_parts.push(format!(
            "file:{}:{}:{}:{}",
            member.name,
            member.path.display(),
            member.size,
            member.revision
        ));
    }
    let manifest = members
        .iter()
        .find(|member| member.name == "export_manifest.json");
    let Some(manifest_member) = manifest else {
        let member_names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        let mapping_hint = detect_container_mapping_format(&member_names);
        for member in members {
            if is_json_name(&member.name) {
                scan_file(
                    &member.path,
                    Some(&member.name),
                    Some(path),
                    options,
                    mapping_hint,
                    budget,
                    occurrences,
                    diagnostics,
                    scanned,
                    scan_truncated,
                    discovery_incomplete,
                    collection_gaps,
                )?;
            } else if is_report_name(&member.name) {
                scan_directory_report(
                    &member,
                    options,
                    budget,
                    associated_reports,
                    diagnostics,
                    collection_gaps,
                    scan_truncated,
                    discovery_incomplete,
                    None,
                )?;
            } else if matches!(
                options.format,
                InputFormat::Auto | InputFormat::ChatgptExporter
            ) && (exporter::is_markdown_name(&member.name)
                || exporter::is_html_name(&member.name))
            {
                scan_exporter_document_file(
                    &member.path,
                    Some(&member.name),
                    Some(path),
                    exporter::is_html_name(&member.name),
                    true,
                    options,
                    budget,
                    occurrences,
                    diagnostics,
                    scanned,
                    scan_truncated,
                    discovery_incomplete,
                    collection_gaps,
                )?;
            }
            if budget.exhausted() {
                *scan_truncated = true;
                diagnostics.push("input scan or decoded-byte budget exhausted".to_owned());
                break;
            }
        }
        return Ok(());
    };

    let manifest_value = read_directory_json(
        manifest_member,
        options,
        budget,
        diagnostics,
        collection_gaps,
    )?
    .ok_or_else(|| anyhow!("native OpenAI export manifest could not be read"))?;
    let selection = parse_manifest(&manifest_value)?;
    scan_manifest_directory(
        path,
        &members,
        &selection,
        options,
        budget,
        occurrences,
        diagnostics,
        associated_reports,
        collection_gaps,
        scanned,
        scan_truncated,
        discovery_incomplete,
    )
}

pub(super) fn is_json_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension == "json" || extension == "jsonl")
}

pub(super) fn is_report_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension == "dat")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_plain_file(
    path: &Path,
    options: &InputOptions,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    observation_parts: &mut Vec<String>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    #[cfg(not(feature = "zip"))]
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    {
        bail!("ZIP input is disabled; rebuild tapes with `--features zip` to read archives");
    }
    budget.add_members(1)?;
    let metadata = fs::metadata(path)?;
    observation_parts.push(format!(
        "file:{}:{}",
        path.display(),
        metadata_revision(&metadata)
    ));
    let path_str = path.to_string_lossy();
    if matches!(
        options.format,
        InputFormat::Auto | InputFormat::ChatgptExporter
    ) && (exporter::is_markdown_name(&path_str) || exporter::is_html_name(&path_str))
    {
        return scan_exporter_document_file(
            path,
            None,
            None,
            exporter::is_html_name(&path_str),
            false,
            options,
            budget,
            occurrences,
            diagnostics,
            scanned,
            scan_truncated,
            discovery_incomplete,
            collection_gaps,
        );
    }
    let mapping_hint = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_chatgpt_exporter_json_filename(name))
        .map(|_| InputFormat::ChatgptExporter);
    scan_file(
        path,
        None,
        None,
        options,
        mapping_hint,
        budget,
        occurrences,
        diagnostics,
        scanned,
        scan_truncated,
        discovery_incomplete,
        collection_gaps,
    )
}

pub(super) fn sniff_exporter_prefix<R: Read>(
    reader: &mut R,
    budget: &Budget,
) -> io::Result<Vec<u8>> {
    let limit = (exporter::EXPORTER_SNIFF_BYTES as u64).min(budget.remaining_decoded());
    let mut prefix = Vec::with_capacity(limit as usize);
    let mut chunk = [0u8; 4096];
    while (prefix.len() as u64) < limit {
        let want = ((limit - prefix.len() as u64) as usize).min(chunk.len());
        let read = reader.read(&mut chunk[..want])?;
        if read == 0 {
            break;
        }
        budget.charge_decoded(read as u64)?;
        prefix.extend_from_slice(&chunk[..read]);
    }
    Ok(prefix)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_exporter_document_bytes(
    bytes: &[u8],
    is_html: bool,
    from_container: bool,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: String,
    options: &InputOptions,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    gaps: &mut Vec<crate::model::ReadGap>,
) {
    let declared = options.format == InputFormat::ChatgptExporter;
    let parsed = if is_html {
        exporter::parse_html_document(bytes, declared)
    } else {
        exporter::parse_markdown_document(bytes, declared)
    };
    let span = ByteSpan {
        start: 0,
        end: bytes.len() as u64,
    };
    match parsed {
        exporter::ExporterDocument::NotMatched => {
            if !from_container {
                *scanned += 1;
                let kind = if is_html { "HTML" } else { "Markdown" };
                diagnostics.push(format!(
                    "{locator}: {kind} document is not a recognized ChatGPT Exporter export"
                ));
                gaps.push(crate::model::ReadGap {
                    span,
                    reason: "unsupported-record-shape".to_owned(),
                });
            }
        }
        exporter::ExporterDocument::Malformed(reason) => {
            if !from_container || declared {
                *scanned += 1;
                diagnostics.push(format!("{locator}: {reason}"));
                gaps.push(crate::model::ReadGap {
                    span,
                    reason: "malformed-record".to_owned(),
                });
            }
        }
        exporter::ExporterDocument::Parsed(record) => {
            *scanned += 1;
            let digest = sha256_hex(bytes);
            let representation = if is_html {
                "chatgpt-exporter-html"
            } else {
                "chatgpt-exporter-markdown"
            };
            record_to_occurrence(
                *record,
                InputFormat::ChatgptExporter,
                "openai",
                representation,
                Some("ChatGPT Exporter"),
                span,
                &digest,
                locator,
                member,
                container,
                source_length,
                revision,
                options,
                occurrences,
                diagnostics,
                gaps,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_exporter_document_file(
    path: &Path,
    member: Option<&str>,
    container: Option<&Path>,
    is_html: bool,
    from_container: bool,
    options: &InputOptions,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    let file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open input {}", path.display()))?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let revision = metadata_revision(&metadata);
    let locator = path.display().to_string();
    let first_occurrence = occurrences.len();
    let diagnostic_start = diagnostics.len();
    let mut gaps = Vec::new();
    let mut reader = BudgetedSourceReader::new(file, budget);

    if from_container && size > options.record_bytes {
        let prefix = match sniff_exporter_prefix(&mut reader, budget) {
            Ok(prefix) => prefix,
            Err(error) if budget.exhausted() => {
                *scan_truncated = true;
                *discovery_incomplete = true;
                diagnostics.push(format!("{locator}: input scan budget exhausted: {error}"));
                let gap = crate::model::ReadGap {
                    span: ByteSpan {
                        start: 0,
                        end: size,
                    },
                    reason: "input-budget".to_owned(),
                };
                if !collection_gaps.contains(&gap) {
                    collection_gaps.push(gap);
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let matches_exporter = if is_html {
            exporter::looks_like_html_prefix(&prefix)
        } else {
            exporter::looks_like_markdown_prefix(&prefix)
        };
        if !matches_exporter {
            return Ok(());
        }
        diagnostics.push(format!("{locator}: member exceeds --record-bytes"));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: size,
            },
            reason: "record-bytes-bound".to_owned(),
        });
        *discovery_incomplete = true;
        for gap in &gaps {
            if !collection_gaps.contains(gap) {
                collection_gaps.push(gap.clone());
            }
        }
        return Ok(());
    }

    let read = read_member_bytes(
        &mut reader,
        &locator,
        size,
        options,
        budget,
        diagnostics,
        &mut gaps,
        options.record_bytes,
        false,
    );
    match read {
        Ok(Some(bytes)) => {
            scan_exporter_document_bytes(
                &bytes,
                is_html,
                from_container,
                &locator,
                member,
                container,
                size,
                revision,
                options,
                occurrences,
                diagnostics,
                scanned,
                &mut gaps,
            );
        }
        Ok(None) => {}
        Err(error) if budget.exhausted() => {
            *scan_truncated = true;
            diagnostics.push(format!("{locator}: input scan budget exhausted: {error}"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: size,
                },
                reason: "input-budget".to_owned(),
            });
        }
        Err(error) => return Err(error),
    }

    if !gaps.is_empty() {
        *discovery_incomplete = true;
    }
    for gap in &gaps {
        if !collection_gaps.contains(gap) {
            collection_gaps.push(gap.clone());
        }
    }
    for occurrence in occurrences.iter_mut().skip(first_occurrence) {
        occurrence.evidence.gaps.extend(gaps.iter().cloned());
        occurrence
            .notes
            .extend(diagnostics[diagnostic_start..].iter().cloned());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_file(
    path: &Path,
    member: Option<&str>,
    container: Option<&Path>,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    let file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open input {}", path.display()))?;
    let metadata = file.metadata()?;
    let revision = metadata_revision(&metadata);
    let locator = path.display().to_string();
    let first_occurrence = occurrences.len();
    let diagnostic_start = diagnostics.len();
    let mut gaps = Vec::new();
    let mut stopped = false;
    let result = scan_reader(
        BudgetedSourceReader::new(file, budget),
        &locator,
        member,
        container,
        metadata.len(),
        revision,
        options,
        mapping_hint,
        budget,
        occurrences,
        diagnostics,
        scanned,
        &mut gaps,
        &mut stopped,
    );
    match result {
        Err(error) if budget.exhausted() => {
            *scan_truncated = true;
            diagnostics.push(format!("{locator}: input scan budget exhausted: {error}"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: metadata.len(),
                },
                reason: "input-budget".to_owned(),
            });
        }
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    if stopped {
        *scan_truncated = true;
    }
    if !gaps.is_empty() || stopped {
        *discovery_incomplete = true;
    }
    for gap in &gaps {
        if !collection_gaps.contains(gap) {
            collection_gaps.push(gap.clone());
        }
    }
    for occurrence in occurrences.iter_mut().skip(first_occurrence) {
        occurrence.evidence.gaps.extend(gaps.iter().cloned());
        occurrence
            .notes
            .extend(diagnostics[diagnostic_start..].iter().cloned());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_directory_report(
    member: &DirectoryMember,
    options: &InputOptions,
    budget: &Budget,
    associated_reports: &mut Vec<AssociatedReport>,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    association: Option<&LibraryAssociation>,
) -> Result<()> {
    let file = crate::backend::open_regular_file(&member.path)
        .with_context(|| format!("open associated report {}", member.path.display()))?;
    let mut reader = BudgetedSourceReader::new(file, budget);
    let report = read_associated_report(
        &mut reader,
        &member.name,
        member.size,
        options,
        budget,
        diagnostics,
        association,
        collection_gaps,
    );
    match report {
        Ok(Some(report)) => associated_reports.push(report),
        Ok(None) => {}
        Err(error) if budget.exhausted() => {
            *scan_truncated = true;
            *discovery_incomplete = true;
            diagnostics.push(format!(
                "{}: input scan or decoded-byte budget exhausted: {error}",
                member.name
            ));
            collection_gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: input budget", member.name),
            });
        }
        Err(error) => {
            *discovery_incomplete = true;
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            collection_gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            });
        }
    }
    Ok(())
}

pub(super) fn read_directory_json(
    member: &DirectoryMember,
    options: &InputOptions,
    budget: &Budget,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<Option<Value>> {
    let file = crate::backend::open_regular_file(&member.path)
        .with_context(|| format!("open native export manifest {}", member.path.display()))?;
    let mut reader = BudgetedSourceReader::new(file, budget);
    let Some(bytes) = read_member_bytes(
        &mut reader,
        &member.name,
        member.size,
        options,
        budget,
        diagnostics,
        collection_gaps,
        MAX_MANIFEST_BYTES,
        false,
    )?
    else {
        return Ok(None);
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(error) => bail!("native OpenAI export manifest is malformed: {error}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_manifest_directory(
    root: &Path,
    members: &[DirectoryMember],
    selection: &ManifestSelection,
    options: &InputOptions,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    associated_reports: &mut Vec<AssociatedReport>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
) -> Result<()> {
    let mut associations = HashMap::new();
    for name in &selection.library_metadata_members {
        let Some(member) = members.iter().find(|member| member.name == *name) else {
            manifest_gap(
                name,
                "declared library metadata member is missing",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        };
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        let Some(value) =
            read_directory_value(member, options, budget, diagnostics, collection_gaps)?
        else {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        };
        associations.extend(parse_library_associations(
            &value,
            name,
            diagnostics,
            collection_gaps,
        ));
    }
    for name in &selection.conversation_members {
        let Some(member) = members.iter().find(|member| member.name == *name) else {
            manifest_gap(
                name,
                "declared conversation member is missing",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        };
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        scan_file(
            &member.path,
            Some(&member.name),
            Some(root),
            options,
            Some(InputFormat::Openai),
            budget,
            occurrences,
            diagnostics,
            scanned,
            scan_truncated,
            discovery_incomplete,
            collection_gaps,
        )?;
        if budget.exhausted() {
            *scan_truncated = true;
            break;
        }
    }
    for name in &selection.library_content_members {
        let Some(member) = members.iter().find(|member| member.name == *name) else {
            manifest_gap(
                name,
                "declared associated-library member is missing",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        };
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        let association = library_association_for(&associations, name);
        scan_directory_report(
            member,
            options,
            budget,
            associated_reports,
            diagnostics,
            collection_gaps,
            scan_truncated,
            discovery_incomplete,
            association.as_ref(),
        )?;
        if budget.exhausted() {
            *scan_truncated = true;
            break;
        }
    }
    Ok(())
}

pub(super) fn read_directory_value(
    member: &DirectoryMember,
    options: &InputOptions,
    budget: &Budget,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<Option<Value>> {
    let file = crate::backend::open_regular_file(&member.path)
        .with_context(|| format!("open library metadata {}", member.path.display()))?;
    let mut reader = BudgetedSourceReader::new(file, budget);
    let Some(bytes) = read_member_bytes(
        &mut reader,
        &member.name,
        member.size,
        options,
        budget,
        diagnostics,
        collection_gaps,
        options.record_bytes,
        false,
    )?
    else {
        return Ok(None);
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            diagnostics.push(format!(
                "{}: malformed library metadata: {error}",
                member.name
            ));
            collection_gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: malformed library metadata", member.name),
            });
            Ok(None)
        }
    }
}

pub(super) fn manifest_member_is_readable(
    actual_size: u64,
    selection: &ManifestSelection,
    name: &str,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> bool {
    let Some(expected_size) = selection.expected_sizes.get(name) else {
        manifest_gap_without_flags(
            name,
            "declared member has no export_files size",
            diagnostics,
            collection_gaps,
        );
        return false;
    };
    if *expected_size != actual_size {
        manifest_gap_without_flags(
            name,
            &format!("size mismatch: manifest={expected_size}, actual={actual_size}"),
            diagnostics,
            collection_gaps,
        );
        return false;
    }
    true
}

pub(super) fn manifest_gap(
    name: &str,
    detail: &str,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
) {
    manifest_gap_without_flags(name, detail, diagnostics, collection_gaps);
    *scan_truncated = true;
    *discovery_incomplete = true;
}

fn manifest_gap_without_flags(
    name: &str,
    detail: &str,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) {
    diagnostics.push(format!("manifest member {name}: {detail}"));
    collection_gaps.push(crate::model::ReadGap {
        span: ByteSpan { start: 0, end: 0 },
        reason: format!("manifest member {name}: {detail}"),
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_member_bytes<R: Read>(
    reader: &mut R,
    name: &str,
    size: u64,
    options: &InputOptions,
    budget: &Budget,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
    maximum: u64,
    verify_end: bool,
) -> Result<Option<Vec<u8>>> {
    if size > maximum {
        diagnostics.push(format!(
            "{name}: member size {size} is above the bounded read size {maximum}"
        ));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: size,
            },
            reason: "member-size-bound".to_owned(),
        });
        return Ok(None);
    }
    if size > options.record_bytes {
        diagnostics.push(format!("{name}: member exceeds --record-bytes"));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: size,
            },
            reason: "record-bytes-bound".to_owned(),
        });
        return Ok(None);
    }
    if size > budget.remaining_decoded() {
        diagnostics.push(format!(
            "{name}: member exceeds remaining decoded-byte budget"
        ));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: size,
            },
            reason: "decoded-byte-bound".to_owned(),
        });
        return Ok(None);
    }
    if !budget.reserve_resident(size) {
        diagnostics.push(format!(
            "{name}: member exceeds remaining resident-byte budget"
        ));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: size,
            },
            reason: "resident-byte-bound".to_owned(),
        });
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    let mut buffer = vec![0u8; 64 * 1024];
    while bytes.len() < size as usize {
        let remaining = size as usize - bytes.len();
        let read_size = remaining.min(buffer.len());
        let read = reader.read(&mut buffer[..read_size])?;
        if read == 0 {
            diagnostics.push(format!(
                "{name}: member ended before its declared uncompressed size"
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: bytes.len() as u64,
                    end: size,
                },
                reason: "member-ended-early".to_owned(),
            });
            return Ok(None);
        }
        budget.charge_decoded(read as u64)?;
        bytes.extend_from_slice(&buffer[..read]);
    }
    if verify_end {
        let mut end = [0; 1];
        let read = reader.read(&mut end)?;
        if read > 0 {
            budget.charge_decoded(read as u64)?;
            diagnostics.push(format!(
                "{name}: member produced more bytes than its declared uncompressed size"
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: size,
                    end: size.saturating_add(read as u64),
                },
                reason: "member-size-mismatch".to_owned(),
            });
            return Ok(None);
        }
    }
    Ok(Some(bytes))
}

pub(super) fn parse_manifest(value: &Value) -> Result<ManifestSelection> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("native OpenAI export manifest must be an object"))?;
    if object.get("version").and_then(Value::as_u64) != Some(1) {
        bail!("native OpenAI export manifest version is unsupported");
    }
    let logical_files = object
        .get("logical_files")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("native OpenAI export manifest has no logical_files object"))?;
    let conversation_members = logical_members(logical_files, "conversations.json", true)?;
    let library_metadata_members = logical_members(logical_files, "library_files.json", false)?;
    let mut library_content_members = Vec::new();
    for (logical_name, entry) in logical_files {
        if logical_name.ends_with(".dat") {
            library_content_members.extend(logical_entry_members(entry, logical_name)?);
        }
    }
    let mut selected = HashSet::new();
    for name in conversation_members
        .iter()
        .chain(library_metadata_members.iter())
        .chain(library_content_members.iter())
    {
        if !selected.insert(name.clone()) {
            bail!("native OpenAI export manifest selects duplicate member {name}");
        }
    }
    let export_files = object
        .get("export_files")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("native OpenAI export manifest has no export_files array"))?;
    let mut expected_sizes = HashMap::new();
    for entry in export_files {
        let entry = entry.as_object().ok_or_else(|| {
            anyhow!("native OpenAI export manifest has a non-object export_files entry")
        })?;
        let path = entry.get("path").and_then(Value::as_str).ok_or_else(|| {
            anyhow!("native OpenAI export manifest export_files entry has no path")
        })?;
        let path = normalize_member_name(path)?;
        let size = entry
            .get("size_bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                anyhow!("native OpenAI export manifest size_bytes is not an unsigned integer")
            })?;
        if expected_sizes.insert(path.clone(), size).is_some() {
            bail!("native OpenAI export manifest has duplicate export_files path {path}");
        }
    }
    Ok(ManifestSelection {
        conversation_members,
        library_metadata_members,
        library_content_members,
        expected_sizes,
    })
}

fn logical_members(
    logical_files: &serde_json::Map<String, Value>,
    logical_name: &str,
    required: bool,
) -> Result<Vec<String>> {
    let Some(entry) = logical_files.get(logical_name) else {
        if required {
            bail!("native OpenAI export manifest has no {logical_name} logical file");
        }
        return Ok(Vec::new());
    };
    logical_entry_members(entry, logical_name)
}

fn logical_entry_members(value: &Value, logical_name: &str) -> Result<Vec<String>> {
    let object = value.as_object().ok_or_else(|| {
        anyhow!("native OpenAI manifest logical file {logical_name} is not an object")
    })?;
    let files = object
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!("native OpenAI manifest logical file {logical_name} has no files array")
        })?;
    let mut names = Vec::with_capacity(files.len());
    let mut seen = HashSet::new();
    for file in files {
        let file = file.as_str().ok_or_else(|| {
            anyhow!("native OpenAI manifest logical file {logical_name} has a non-string member")
        })?;
        let file = normalize_member_name(file)?;
        if !seen.insert(file.clone()) {
            bail!("native OpenAI manifest logical file {logical_name} selects duplicate member {file}");
        }
        names.push(file);
    }
    let sharded = object.get("sharded").and_then(Value::as_bool);
    if let Some(sharded) = sharded {
        if sharded != (names.len() > 1) {
            bail!("native OpenAI manifest logical file {logical_name} has inconsistent sharded metadata");
        }
    }
    if let Some(shard_count) = object.get("shard_count").and_then(Value::as_u64) {
        if shard_count != names.len() as u64 {
            bail!(
                "native OpenAI manifest logical file {logical_name} has inconsistent shard_count"
            );
        }
    }
    if names.is_empty() {
        bail!("native OpenAI manifest logical file {logical_name} selects no members");
    }
    Ok(names)
}

pub(super) fn normalize_member_name(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') || name.starts_with('/') {
        bail!("supplied archive member name is not a relative path: {name:?}");
    }
    let mut components = Vec::new();
    for component in name.split('/') {
        match component {
            "" | "." => {}
            ".." => bail!("supplied archive member escapes its container: {name}"),
            component => components.push(component),
        }
    }
    if components.is_empty() {
        bail!("supplied archive member name is empty after normalization");
    }
    let normalized = components.join("/");
    if normalized.len() > MAX_MEMBER_NAME_BYTES {
        bail!("supplied archive member name exceeds {MAX_MEMBER_NAME_BYTES} bytes");
    }
    Ok(normalized)
}

pub(super) fn parse_library_associations(
    value: &Value,
    member: &str,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
) -> HashMap<String, LibraryAssociation> {
    let Some(entries) = value.as_array() else {
        diagnostics.push(format!("{member}: library metadata is not an array"));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan { start: 0, end: 0 },
            reason: format!("{member}: library metadata is not an array"),
        });
        return HashMap::new();
    };
    let mut associations = HashMap::new();
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            diagnostics.push(format!(
                "{member}: library metadata contains a non-object entry"
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan { start: 0, end: 0 },
                reason: format!("{member}: non-object library metadata entry"),
            });
            continue;
        };
        let file_id = entry
            .get("file_id")
            .and_then(Value::as_str)
            .or_else(|| entry["id"]["id"].as_str())
            .or_else(|| entry.get("artifact_id").and_then(Value::as_str))
            .map(str::to_owned);
        let Some(file_id) = file_id else {
            continue;
        };
        let string = |field: &str| entry.get(field).and_then(Value::as_str).map(str::to_owned);
        let association = LibraryAssociation {
            file_id: Some(file_id.clone()),
            backing: string("backing_conversation_id"),
            originating: string("origination_thread_id")
                .or_else(|| string("initiating_conversation_id")),
            origin_message: string("origination_message_id"),
        };
        associations.insert(file_id, association);
    }
    associations
}

pub(super) fn library_association_for(
    associations: &HashMap<String, LibraryAssociation>,
    member: &str,
) -> Option<LibraryAssociation> {
    let basename = member.rsplit('/').next().unwrap_or(member);
    // The official export's `file_id` is the member stem: `file_<hex>` names
    // `file_<hex>.dat`.
    associations
        .get(member)
        .or_else(|| associations.get(basename))
        .or_else(|| {
            basename
                .strip_suffix(".dat")
                .and_then(|stem| associations.get(stem))
        })
        .cloned()
}

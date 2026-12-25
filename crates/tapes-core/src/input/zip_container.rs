//! Bounded in-place ZIP container preflight and member scanning.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use zip::ZipArchive;

use crate::model::ByteSpan;

use super::budget::{Budget, BudgetedSourceReader};
use super::citations::read_associated_report;
use super::container::{
    is_json_name, is_report_name, library_association_for, manifest_gap,
    manifest_member_is_readable, normalize_member_name, parse_library_associations, parse_manifest,
    read_member_bytes, scan_exporter_document_bytes, sniff_exporter_prefix, LibraryAssociation,
    ManifestSelection, MAX_MANIFEST_BYTES, MAX_MEMBER_NAME_BYTES,
};
use super::normalize::detect_container_mapping_format;
use super::scanner::scan_reader;
use super::{
    exporter, metadata_revision, AssociatedReport, InputFormat, InputOccurrence, InputOptions,
    MAX_MEMBERS,
};

const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_EOCD_SEARCH_BYTES: u64 = 65_557;

#[derive(Clone, Debug)]
pub(super) struct ZipMemberMetadata {
    name: String,
    index: usize,
    compressed_size: u64,
    size: u64,
    crc32: u32,
    is_dir: bool,
    is_symlink: bool,
}

pub(super) fn is_zip_path(path: &Path, budget: &Budget) -> Result<bool> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    {
        return Ok(true);
    }
    let mut file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open input {}", path.display()))?;
    let mut magic = [0; 4];
    let read = file.read(&mut magic)?;
    budget.charge_scan(read as u64)?;
    Ok(
        read == 4
            && (magic == *b"PK\x03\x04" || magic == *b"PK\x05\x06" || magic == *b"PK\x07\x08"),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_zip(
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
    let metadata = fs::metadata(path)?;
    let members = preflight_zip(path, budget)?;
    budget.add_members(members.len())?;
    for member in &members {
        if !budget.reserve_resident(member.name.len() as u64 + 64) {
            bail!("supplied ZIP member index exceeds the resident-byte budget");
        }
        observation_parts.push(format!(
            "zip:{}:{}:{}:{}:{}:{}",
            path.display(),
            metadata_revision(&metadata),
            member.name,
            member.compressed_size,
            member.size,
            member.crc32
        ));
    }
    let file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open input archive {}", path.display()))?;
    let mut archive = ZipArchive::new(BudgetedSourceReader::new(file, budget))
        .context("read supplied ZIP central directory")?;
    if archive.len() != members.len() {
        bail!("supplied ZIP central directory changed during inspection");
    }
    for (expected, actual) in members.iter().zip(archive.file_names()) {
        if normalize_member_name(actual)? != expected.name {
            bail!("supplied ZIP member names changed during inspection");
        }
    }
    let manifest_index = members
        .iter()
        .find(|member| member.name == "export_manifest.json" && !member.is_dir)
        .map(|member| member.index);
    if let Some(index) = manifest_index {
        let manifest_meta = &members[index];
        let value = read_zip_value(
            &mut archive,
            manifest_meta,
            options,
            budget,
            diagnostics,
            collection_gaps,
            MAX_MANIFEST_BYTES,
        )?
        .ok_or_else(|| anyhow!("native OpenAI export manifest could not be read"))?;
        let selection = parse_manifest(&value)?;
        scan_manifest_zip(
            path,
            &members,
            &mut archive,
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
        )?;
    } else {
        scan_raw_zip(
            path,
            &members,
            &mut archive,
            options,
            budget,
            occurrences,
            diagnostics,
            associated_reports,
            collection_gaps,
            scanned,
            scan_truncated,
            discovery_incomplete,
        )?;
    }
    Ok(())
}

pub(super) fn preflight_zip(path: &Path, budget: &Budget) -> Result<Vec<ZipMemberMetadata>> {
    let file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open input archive {}", path.display()))?;
    let metadata = file.metadata()?;
    let file_length = metadata.len();
    let mut reader = BudgetedSourceReader::new(file, budget);
    let tail_length = file_length.min(MAX_ZIP_EOCD_SEARCH_BYTES) as usize;
    if tail_length < 22 {
        bail!("supplied ZIP is too small to contain an end-of-central-directory record");
    }
    reader.seek(SeekFrom::Start(file_length - tail_length as u64))?;
    let mut tail = vec![0; tail_length];
    reader.read_exact(&mut tail)?;
    let eocd_offset = (0..=tail_length - 22)
        .rev()
        .find_map(|offset| {
            if &tail[offset..offset + 4] != b"PK\x05\x06" {
                return None;
            }
            let comment_length = le_u16(&tail[offset + 20..offset + 22])? as usize;
            (offset.checked_add(22)?.checked_add(comment_length)? == tail_length).then_some(offset)
        })
        .ok_or_else(|| anyhow!("supplied ZIP has no valid end-of-central-directory record"))?;
    let eocd_absolute = file_length - tail_length as u64 + eocd_offset as u64;
    let disk = le_u16(&tail[eocd_offset + 4..eocd_offset + 6]).unwrap_or_default();
    let central_disk = le_u16(&tail[eocd_offset + 6..eocd_offset + 8]).unwrap_or_default();
    let entries_on_disk = le_u16(&tail[eocd_offset + 8..eocd_offset + 10]).unwrap_or_default();
    let entries_total = le_u16(&tail[eocd_offset + 10..eocd_offset + 12]).unwrap_or_default();
    let central_size_32 = le_u32(&tail[eocd_offset + 12..eocd_offset + 16]).unwrap_or_default();
    let central_offset_32 = le_u32(&tail[eocd_offset + 16..eocd_offset + 20]).unwrap_or_default();
    if disk != 0 || central_disk != 0 || entries_on_disk != entries_total {
        bail!("multi-disk supplied ZIP archives are unsupported");
    }
    let needs_zip64 =
        entries_total == u16::MAX || central_size_32 == u32::MAX || central_offset_32 == u32::MAX;
    let (entry_count, central_size, central_end) = if needs_zip64 {
        if eocd_absolute < 20 {
            bail!("supplied ZIP has ZIP64 markers without a ZIP64 locator");
        }
        reader.seek(SeekFrom::Start(eocd_absolute - 20))?;
        let mut locator = [0; 20];
        reader.read_exact(&mut locator)?;
        if &locator[..4] != b"PK\x06\x07" {
            bail!("supplied ZIP has ZIP64 markers without a ZIP64 locator");
        }
        let zip64_offset = le_u64(&locator[8..16])
            .ok_or_else(|| anyhow!("supplied ZIP has an invalid ZIP64 locator"))?;
        reader.seek(SeekFrom::Start(zip64_offset))?;
        let mut header = [0; 56];
        reader.read_exact(&mut header)?;
        if &header[..4] != b"PK\x06\x06" {
            bail!("supplied ZIP has an invalid ZIP64 end-of-central-directory record");
        }
        let record_size = le_u64(&header[4..12]).unwrap_or_default();
        if record_size < 44 {
            bail!("supplied ZIP has a short ZIP64 end-of-central-directory record");
        }
        let disk = le_u32(&header[16..20]).unwrap_or_default();
        let central_disk = le_u32(&header[20..24]).unwrap_or_default();
        let entries_on_disk = le_u64(&header[24..32]).unwrap_or_default();
        let entries_total = le_u64(&header[32..40]).unwrap_or_default();
        if disk != 0 || central_disk != 0 || entries_on_disk != entries_total {
            bail!("multi-disk supplied ZIP archives are unsupported");
        }
        (
            entries_total,
            le_u64(&header[40..48]).unwrap_or_default(),
            zip64_offset,
        )
    } else {
        (entries_total as u64, central_size_32 as u64, eocd_absolute)
    };
    if entry_count > MAX_MEMBERS as u64 {
        bail!("supplied ZIP has {entry_count} members, above the {MAX_MEMBERS} limit");
    }
    if central_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES {
        bail!(
            "supplied ZIP central directory is {central_size} bytes, above the {MAX_ZIP_CENTRAL_DIRECTORY_BYTES} limit"
        );
    }
    let central_start = central_end
        .checked_sub(central_size)
        .ok_or_else(|| anyhow!("supplied ZIP central directory precedes the archive"))?;
    if central_end > file_length || central_start > file_length {
        bail!("supplied ZIP central directory lies outside the archive");
    }
    reader.seek(SeekFrom::Start(central_start))?;
    let mut members = Vec::with_capacity(entry_count as usize);
    let mut names = HashSet::new();
    for index in 0..entry_count as usize {
        let mut header = [0; 46];
        reader.read_exact(&mut header)?;
        if &header[..4] != b"PK\x01\x02" {
            bail!("supplied ZIP central directory has an invalid member header");
        }
        let version_made = le_u16(&header[4..6]).unwrap_or_default();
        let compressed_size = le_u32(&header[20..24]).unwrap_or_default();
        let size = le_u32(&header[24..28]).unwrap_or_default();
        let name_length = le_u16(&header[28..30]).unwrap_or_default() as usize;
        let extra_length = le_u16(&header[30..32]).unwrap_or_default() as usize;
        let comment_length = le_u16(&header[32..34]).unwrap_or_default() as usize;
        let crc32 = le_u32(&header[16..20]).unwrap_or_default();
        let external_attributes = le_u32(&header[38..42]).unwrap_or_default();
        if name_length > MAX_MEMBER_NAME_BYTES {
            bail!("supplied ZIP member name exceeds {MAX_MEMBER_NAME_BYTES} bytes");
        }
        if compressed_size == u32::MAX || size == u32::MAX {
            bail!("ZIP64 member size metadata is unsupported by bounded input reading");
        }
        let mut raw_name = vec![0; name_length];
        reader.read_exact(&mut raw_name)?;
        let raw_name =
            String::from_utf8(raw_name).context("supplied ZIP member name is not valid UTF-8")?;
        let name = normalize_member_name(&raw_name)?;
        if !names.insert(name.clone()) {
            bail!("supplied ZIP has duplicate normalized member {name}");
        }
        discard_bytes(&mut reader, extra_length.saturating_add(comment_length))?;
        let mode = if version_made >> 8 == 3 {
            external_attributes >> 16
        } else {
            0
        };
        let is_symlink = mode & 0o170000 == 0o120000;
        if is_symlink {
            bail!("supplied ZIP contains symlink member {name}");
        }
        let is_dir = raw_name.ends_with('/') || mode & 0o170000 == 0o040000;
        let entry_end = reader.stream_position()?;
        if entry_end > central_end {
            bail!("supplied ZIP central directory member exceeds its declared size");
        }
        members.push(ZipMemberMetadata {
            name,
            index,
            compressed_size: compressed_size as u64,
            size: size as u64,
            crc32,
            is_dir,
            is_symlink,
        });
    }
    if reader.stream_position()? != central_end {
        bail!("supplied ZIP central directory size does not match its member headers");
    }
    Ok(members)
}

fn discard_bytes<R: Read>(reader: &mut R, mut bytes: usize) -> io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    while bytes > 0 {
        let read_size = bytes.min(buffer.len());
        let read = reader.read(&mut buffer[..read_size])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "ZIP central directory ended before its declared member fields",
            ));
        }
        bytes -= read;
    }
    Ok(())
}

fn le_u16(value: &[u8]) -> Option<u16> {
    (value.len() >= 2).then(|| u16::from_le_bytes([value[0], value[1]]))
}

fn le_u32(value: &[u8]) -> Option<u32> {
    (value.len() >= 4).then(|| u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn le_u64(value: &[u8]) -> Option<u64> {
    (value.len() >= 8).then(|| {
        u64::from_le_bytes([
            value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
        ])
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_manifest_zip<R: Read + Seek>(
    path: &Path,
    members: &[ZipMemberMetadata],
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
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
        if member.is_dir || member.is_symlink {
            manifest_gap(
                name,
                "declared library metadata member is not a regular file",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        }
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        let value = match read_zip_value(
            archive,
            member,
            options,
            budget,
            diagnostics,
            collection_gaps,
            options.record_bytes,
        ) {
            Ok(Some(value)) => value,
            Ok(None) => {
                *discovery_incomplete = true;
                *scan_truncated = true;
                continue;
            }
            Err(error) => {
                manifest_gap(
                    name,
                    &format!("library metadata is unreadable: {error:#}"),
                    diagnostics,
                    collection_gaps,
                    scan_truncated,
                    discovery_incomplete,
                );
                continue;
            }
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
        if member.is_dir || member.is_symlink {
            manifest_gap(
                name,
                "declared conversation member is not a regular file",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        }
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        scan_zip_conversation(
            path,
            member,
            archive,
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
        if member.is_dir || member.is_symlink {
            manifest_gap(
                name,
                "declared associated-library member is not a regular file",
                diagnostics,
                collection_gaps,
                scan_truncated,
                discovery_incomplete,
            );
            continue;
        }
        if !manifest_member_is_readable(member.size, selection, name, diagnostics, collection_gaps)
        {
            *discovery_incomplete = true;
            *scan_truncated = true;
            continue;
        }
        let association = library_association_for(&associations, name);
        scan_zip_report(
            member,
            archive,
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

#[allow(clippy::too_many_arguments)]
fn scan_raw_zip<R: Read + Seek>(
    path: &Path,
    members: &[ZipMemberMetadata],
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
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
    let member_names: Vec<&str> = members
        .iter()
        .filter(|member| !member.is_dir && !member.is_symlink)
        .map(|member| member.name.as_str())
        .collect();
    let mapping_hint = detect_container_mapping_format(&member_names);
    for member in members {
        if member.is_dir || member.is_symlink {
            continue;
        }
        if is_json_name(&member.name) {
            scan_zip_conversation(
                path,
                member,
                archive,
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
            scan_zip_report(
                member,
                archive,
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
            scan_zip_exporter_document(
                path,
                member,
                archive,
                exporter::is_html_name(&member.name),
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
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_zip_exporter_document<R: Read + Seek>(
    path: &Path,
    member: &ZipMemberMetadata,
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
    is_html: bool,
    options: &InputOptions,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    let first_occurrence = occurrences.len();
    let diagnostic_start = diagnostics.len();
    let mut gaps = Vec::new();
    let revision = format!(
        "zip-member:{}:{}:{}:{}",
        member.name, member.size, member.compressed_size, member.crc32
    );
    let mut member_file = match archive.by_index(member.index) {
        Ok(member_file) => member_file,
        Err(error) => {
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            let gap = crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            };
            if !collection_gaps.contains(&gap) {
                collection_gaps.push(gap);
            }
            *discovery_incomplete = true;
            *scan_truncated = true;
            return Ok(());
        }
    };

    if member.size > options.record_bytes {
        let prefix = match sniff_exporter_prefix(&mut member_file, budget) {
            Ok(prefix) => prefix,
            Err(error) if budget.exhausted() => {
                *scan_truncated = true;
                *discovery_incomplete = true;
                diagnostics.push(format!(
                    "{}: input byte budget exhausted: {error}",
                    member.name
                ));
                let gap = crate::model::ReadGap {
                    span: ByteSpan {
                        start: 0,
                        end: member.size,
                    },
                    reason: "input-budget".to_owned(),
                };
                if !collection_gaps.contains(&gap) {
                    collection_gaps.push(gap);
                }
                return Ok(());
            }
            Err(_) => return Ok(()),
        };
        let matches_exporter = if is_html {
            exporter::looks_like_html_prefix(&prefix)
        } else {
            exporter::looks_like_markdown_prefix(&prefix)
        };
        if !matches_exporter {
            return Ok(());
        }
        diagnostics.push(format!("{}: member exceeds --record-bytes", member.name));
        let gap = crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: member.size,
            },
            reason: "record-bytes-bound".to_owned(),
        };
        if !collection_gaps.contains(&gap) {
            collection_gaps.push(gap);
        }
        *discovery_incomplete = true;
        return Ok(());
    }

    let read = read_member_bytes(
        &mut member_file,
        &member.name,
        member.size,
        options,
        budget,
        diagnostics,
        &mut gaps,
        options.record_bytes,
        true,
    );
    match read {
        Ok(Some(bytes)) => {
            scan_exporter_document_bytes(
                &bytes,
                is_html,
                true,
                &path.display().to_string(),
                Some(&member.name),
                Some(path),
                member.size,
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
            diagnostics.push(format!(
                "{}: input byte budget exhausted: {error}",
                member.name
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: "input-budget".to_owned(),
            });
        }
        Err(error) => {
            *scan_truncated = true;
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            });
        }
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
fn scan_zip_conversation<R: Read + Seek>(
    path: &Path,
    member: &ZipMemberMetadata,
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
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
    let first_occurrence = occurrences.len();
    let diagnostic_start = diagnostics.len();
    let mut gaps = Vec::new();
    let mut stopped = false;
    let revision = format!(
        "zip-member:{}:{}:{}:{}",
        member.name, member.size, member.compressed_size, member.crc32
    );
    let mut member_file = match archive.by_index(member.index) {
        Ok(member_file) => member_file,
        Err(error) => {
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            let gap = crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            };
            if !collection_gaps.contains(&gap) {
                collection_gaps.push(gap);
            }
            *discovery_incomplete = true;
            *scan_truncated = true;
            return Ok(());
        }
    };
    let result = scan_reader(
        &mut member_file,
        &path.display().to_string(),
        Some(&member.name),
        Some(path),
        member.size,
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
    let mut failed_verification = false;
    if let Err(error) = result {
        if budget.exhausted() {
            *scan_truncated = true;
            diagnostics.push(format!(
                "{}: input byte budget exhausted: {error}",
                member.name
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: "input-budget".to_owned(),
            });
        } else {
            failed_verification = true;
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            });
        }
    }
    if let Err(error) = drain_zip_member(&mut member_file, budget) {
        failed_verification |= !budget.exhausted();
        diagnostics.push(format!("{}: unreadable member tail: {error}", member.name));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start: 0,
                end: member.size,
            },
            reason: format!("{}: corrupt member", member.name),
        });
    }
    // Decompression and checksum errors mean the bytes already parsed are not
    // the archived bytes, so nothing parsed from them is evidence.
    if failed_verification && occurrences.len() > first_occurrence {
        diagnostics.push(format!(
            "{}: withheld {} record(s) because the member failed verification",
            member.name,
            occurrences.len() - first_occurrence
        ));
        occurrences.truncate(first_occurrence);
        *scan_truncated = true;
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
fn scan_zip_report<R: Read + Seek>(
    member: &ZipMemberMetadata,
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
    options: &InputOptions,
    budget: &Budget,
    associated_reports: &mut Vec<AssociatedReport>,
    diagnostics: &mut Vec<String>,
    collection_gaps: &mut Vec<crate::model::ReadGap>,
    scan_truncated: &mut bool,
    discovery_incomplete: &mut bool,
    association: Option<&LibraryAssociation>,
) -> Result<()> {
    let mut member_file = match archive.by_index(member.index) {
        Ok(member_file) => member_file,
        Err(error) => {
            *discovery_incomplete = true;
            *scan_truncated = true;
            diagnostics.push(format!("{}: unreadable member: {error:#}", member.name));
            collection_gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: unreadable member", member.name),
            });
            return Ok(());
        }
    };
    let report = read_associated_report(
        &mut member_file,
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
                "{}: input byte budget exhausted: {error}",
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

fn read_zip_value<R: Read + Seek>(
    archive: &mut ZipArchive<BudgetedSourceReader<'_, R>>,
    member: &ZipMemberMetadata,
    options: &InputOptions,
    budget: &Budget,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
    maximum: u64,
) -> Result<Option<Value>> {
    let mut member_file = archive
        .by_index(member.index)
        .with_context(|| format!("open ZIP member {}", member.name))?;
    let Some(bytes) = read_member_bytes(
        &mut member_file,
        &member.name,
        member.size,
        options,
        budget,
        diagnostics,
        gaps,
        maximum,
        true,
    )?
    else {
        return Ok(None);
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            diagnostics.push(format!("{}: malformed JSON member: {error}", member.name));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: member.size,
                },
                reason: format!("{}: malformed JSON member", member.name),
            });
            Ok(None)
        }
    }
}

fn drain_zip_member<R: Read>(reader: &mut R, budget: &Budget) -> io::Result<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        budget.charge_decoded(read as u64)?;
    }
}

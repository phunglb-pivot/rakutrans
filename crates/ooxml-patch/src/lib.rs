//! Lossless OOXML (DOCX / PPTX / XLSX) XML patcher over ZIP archives.
//!
//! Design invariant:
//! - Only target XML parts (e.g. `word/document.xml`, `ppt/slides/slide*.xml`,
//!   `xl/sharedStrings.xml`, `xl/comments*.xml`, `xl/worksheets/sheet*.xml`)
//!   are parsed and serialized via `xot`.
//! - Every other archive entry (images, styles, themes, charts, drawings, relationships, macros)
//!   is copied verbatim via `ZipWriter::raw_copy_file` with zero re-encoding or XML mutation.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use thiserror::Error;
use xot::output::xml::{Declaration, Parameters};
use xot::{Node, Xot};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const WORD_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
pub const DRAWING_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
pub const PRES_NS: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
pub const SPREADSHEET_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
pub const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const PKG_REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
pub const CONTENT_TYPES_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";

#[derive(Debug, Error)]
pub enum OoxmlError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("XML parse error in '{part}': {source}")]
    XmlParse {
        part: String,
        #[source]
        source: xot::ParseError,
    },
    #[error("XML manipulation error in '{part}': {source}")]
    XmlOp {
        part: String,
        #[source]
        source: xot::Error,
    },
}

pub type Result<T> = std::result::Result<T, OoxmlError>;

/// Summary statistics from patching an OOXML archive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchReport {
    pub total_entries: usize,
    pub patched_parts: usize,
    pub raw_copied_parts: usize,
    pub added_parts: usize,
    pub texts_updated: usize,
}

/// Lists all entry paths inside an OOXML ZIP archive in archive order.
pub fn list_archive_entries(src: &Path) -> Result<Vec<String>> {
    let mut archive = ZipArchive::new(File::open(src)?)?;
    let mut names = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        names.push(entry.name()?.into_owned());
    }
    Ok(names)
}

/// Reads a single entry from an OOXML ZIP archive by exact path, returning `Ok(None)` if absent.
pub fn read_archive_entry(src: &Path, entry_name: &str) -> Result<Option<Vec<u8>>> {
    let mut archive = ZipArchive::new(File::open(src)?)?;
    match archive.by_name(entry_name) {
        Ok(mut entry) => {
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            Ok(Some(buf))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(err) => Err(OoxmlError::Zip(err)),
    }
}

/// Reads all archive entries whose path satisfies `predicate`, preserving archive order.
pub fn read_matching_entries(
    src: &Path,
    predicate: impl Fn(&str) -> bool,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = ZipArchive::new(File::open(src)?)?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let name = {
            let entry = archive.by_index_raw(i)?;
            entry.name()?.into_owned()
        };
        if !predicate(&name) {
            continue;
        }
        let mut entry = archive.by_index(i)?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        out.push((name, buf));
    }
    Ok(out)
}

/// Writes a new OOXML ZIP archive by copying untouched entries verbatim (`raw_copy_file`),
/// replacing entries present in `replacements`, and appending new entries from `additions`.
pub fn write_patched_ooxml_archive(
    src: &Path,
    dst: &Path,
    replacements: &HashMap<String, Vec<u8>>,
    additions: &[(String, Vec<u8>)],
) -> Result<PatchReport> {
    let src_file = File::open(src)?;
    let mut archive = ZipArchive::new(src_file)?;

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let dst_file = File::create(dst)?;
    let mut writer = ZipWriter::new(dst_file);

    let mut report = PatchReport {
        total_entries: archive.len(),
        ..Default::default()
    };
    let mut written_names: HashSet<String> =
        HashSet::with_capacity(archive.len() + additions.len());
    let deflate_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    for i in 0..archive.len() {
        let name = {
            let entry = archive.by_index_raw(i)?;
            entry.name()?.into_owned()
        };
        written_names.insert(name.clone());

        if let Some(patched_bytes) = replacements.get(&name) {
            writer.start_file(&name, deflate_opts)?;
            writer.write_all(patched_bytes)?;
            report.patched_parts += 1;
        } else {
            let raw_entry = archive.by_index_raw(i)?;
            writer.raw_copy_file(raw_entry)?;
            report.raw_copied_parts += 1;
        }
    }

    for (new_name, new_bytes) in additions {
        if written_names.insert(new_name.clone()) {
            writer.start_file(new_name, deflate_opts)?;
            writer.write_all(new_bytes)?;
            report.added_parts += 1;
        }
    }

    writer.finish()?;
    Ok(report)
}

/// Patches matching XML parts inside an OOXML ZIP archive while raw-copying all other parts.
pub fn patch_ooxml_archive<P, F>(
    src: &Path,
    dst: &Path,
    should_patch: P,
    mut transform_part: F,
) -> Result<PatchReport>
where
    P: Fn(&str) -> bool,
    F: FnMut(&str, &[u8]) -> Result<Option<(Vec<u8>, usize)>>,
{
    let src_file = File::open(src)?;
    let mut archive = ZipArchive::new(src_file)?;

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let dst_file = File::create(dst)?;
    let mut writer = ZipWriter::new(dst_file);

    let mut report = PatchReport {
        total_entries: archive.len(),
        ..Default::default()
    };

    for i in 0..archive.len() {
        let name = {
            let entry = archive.by_index_raw(i)?;
            entry.name()?.into_owned()
        };

        if should_patch(&name) {
            let mut raw_bytes = Vec::new();
            {
                let mut entry = archive.by_index(i)?;
                entry.read_to_end(&mut raw_bytes)?;
            }

            if let Some((patched_bytes, updated_count)) = transform_part(&name, &raw_bytes)? {
                let options =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                writer.start_file(&name, options)?;
                writer.write_all(&patched_bytes)?;
                report.patched_parts += 1;
                report.texts_updated += updated_count;
                continue;
            }
        }

        // Lossless verbatim copy (zero decompression/recompression, exact original bytes).
        let raw_entry = archive.by_index_raw(i)?;
        writer.raw_copy_file(raw_entry)?;
        report.raw_copied_parts += 1;
    }

    writer.finish()?;
    Ok(report)
}

/// Parses XML bytes into a `(Xot, document_node)` pair.
pub fn parse_xml(bytes: &[u8], part_name: &str) -> Result<(Xot, Node)> {
    let mut xot = Xot::new();
    let doc = xot
        .parse_bytes(bytes)
        .map_err(|source| OoxmlError::XmlParse {
            part: part_name.to_owned(),
            source,
        })?;
    Ok((xot, doc))
}

/// Serializes an XML document with an Office-compatible XML declaration.
pub fn serialize_xml(xot: &Xot, doc: Node, part_name: &str) -> Result<Vec<u8>> {
    let params = Parameters {
        declaration: Some(Declaration {
            encoding: Some("UTF-8".to_owned()),
            standalone: Some(true),
        }),
        ..Default::default()
    };
    let mut out = Vec::new();
    xot.serialize_xml_write(params, doc, &mut out)
        .map_err(|source| OoxmlError::XmlOp {
            part: part_name.to_owned(),
            source,
        })?;
    Ok(out)
}

/// Parses an XML part with `xot`, invokes `mutate`, and serializes back with an Office-compatible
/// XML declaration (`<?xml version="1.0" encoding="UTF-8" standalone="yes"?>`) if modified.
pub fn patch_xml_part<F>(
    part_name: &str,
    bytes: &[u8],
    mutate: F,
) -> Result<Option<(Vec<u8>, usize)>>
where
    F: FnOnce(&mut Xot, Node) -> std::result::Result<usize, xot::Error>,
{
    let (mut xot, doc) = parse_xml(bytes, part_name)?;
    let updated = mutate(&mut xot, doc).map_err(|source| OoxmlError::XmlOp {
        part: part_name.to_owned(),
        source,
    })?;
    if updated == 0 {
        return Ok(None);
    }

    let out = serialize_xml(&xot, doc, part_name)?;
    Ok(Some((out, updated)))
}

/// Resolves an OOXML relationship `Target` relative to `base_dir` (e.g. `"xl"` or `"word"`).
pub fn resolve_rel_target(base_dir: &str, target: &str) -> String {
    let trimmed = target.trim();
    if let Some(abs) = trimmed.strip_prefix('/') {
        return abs.to_owned();
    }
    let mut parts: Vec<&str> = base_dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Parsed OOXML relationship entry from a `.rels` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipEntry {
    pub id: String,
    pub rel_type: String,
    pub target: String,
}

/// Parses a `.rels` XML payload into [`RelationshipEntry`] items.
pub fn parse_relationships(bytes: &[u8], part_name: &str) -> Result<Vec<RelationshipEntry>> {
    let (xot, doc) = parse_xml(bytes, part_name)?;
    let mut entries = Vec::new();
    for node in xot.descendants(doc) {
        if !is_element_named(&xot, node, PKG_REL_NS, "Relationship") {
            continue;
        }
        let id = get_attr(&xot, node, None, "Id").unwrap_or_default();
        let rel_type = get_attr(&xot, node, None, "Type").unwrap_or_default();
        let target = get_attr(&xot, node, None, "Target").unwrap_or_default();
        if !id.is_empty() && !target.is_empty() {
            entries.push(RelationshipEntry {
                id,
                rel_type,
                target,
            });
        }
    }
    Ok(entries)
}

/// Checks whether `node` is an XML element with namespace `ns` and local name `local`.
pub fn is_element_named(xot: &Xot, node: Node, ns: &str, local: &str) -> bool {
    let Some(el) = xot.element(node) else {
        return false;
    };
    let (el_local, el_ns) = xot.name_ns_str(el.name());
    el_local == local && el_ns == ns
}

/// Reads an attribute value on `elem` by optional namespace URI and local name.
pub fn get_attr(xot: &Xot, elem: Node, ns: Option<&str>, local: &str) -> Option<String> {
    let attrs = xot.attributes(elem);
    let target_ns = ns.unwrap_or("");
    for (name_id, val) in attrs.iter() {
        let (attr_local, attr_ns) = xot.name_ns_str(name_id);
        if attr_local == local && attr_ns == target_ns {
            return Some(val.clone());
        }
    }
    None
}

/// Finds the first direct child element of `parent` matching `(ns, local)`.
pub fn find_direct_child(xot: &Xot, parent: Node, ns: &str, local: &str) -> Option<Node> {
    xot.children(parent)
        .find(|&child| is_element_named(xot, child, ns, local))
}

/// Returns all direct child elements of `parent` matching `(ns, local)`.
pub fn find_direct_children(xot: &Xot, parent: Node, ns: &str, local: &str) -> Vec<Node> {
    xot.children(parent)
        .filter(|&child| is_element_named(xot, child, ns, local))
        .collect()
}

/// Sets the direct text content of `elem`, optionally maintaining `xml:space="preserve"`
/// whenever `new_text` has leading or trailing whitespace.
pub fn set_element_text(
    xot: &mut Xot,
    elem: Node,
    new_text: &str,
    preserve_space: bool,
) -> std::result::Result<(), xot::Error> {
    let existing_children: Vec<Node> = xot.children(elem).collect();
    let mut updated_existing = false;
    for child in existing_children {
        if let Some(txt) = xot.text_mut(child) {
            if !updated_existing {
                txt.set(new_text);
                updated_existing = true;
            } else {
                xot.remove(child)?;
            }
        }
    }
    if !updated_existing && !new_text.is_empty() {
        xot.append_text(elem, new_text)?;
    }

    if preserve_space {
        let xml_space = xot.xml_space_name();
        if new_text.starts_with(char::is_whitespace) || new_text.ends_with(char::is_whitespace) {
            xot.attributes_mut(elem)
                .insert(xml_space, "preserve".to_owned());
        } else {
            xot.remove_attribute(elem, xml_space);
        }
    }
    Ok(())
}

/// Concatenates all direct text child nodes of `elem`.
pub fn extract_direct_text(xot: &Xot, elem: Node) -> String {
    let mut out = String::new();
    for child in xot.children(elem) {
        if let Some(s) = xot.text_str(child) {
            out.push_str(s);
        }
    }
    out
}

fn is_translatable_text(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.chars().any(char::is_alphabetic)
}

/// Checks whether a ZIP part path is a DOCX text-bearing XML part.
pub fn is_docx_text_part(name: &str) -> bool {
    name == "word/document.xml"
        || name == "word/footnotes.xml"
        || name == "word/endnotes.xml"
        || (name.starts_with("word/header") && name.ends_with(".xml"))
        || (name.starts_with("word/footer") && name.ends_with(".xml"))
}

/// Checks whether a ZIP part path is a PPTX slide or speaker-notes XML part.
pub fn is_pptx_text_part(name: &str) -> bool {
    (name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
        || (name.starts_with("ppt/notesSlides/notesSlide") && name.ends_with(".xml"))
}

/// Checks whether a ZIP part path is an XLSX string/worksheet/comment XML part.
pub fn is_xlsx_text_part(name: &str) -> bool {
    name == "xl/sharedStrings.xml"
        || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
        || (name.starts_with("xl/comments") && name.ends_with(".xml"))
}

/// PoC round-trip patcher for DOCX: transforms `<w:t>` text runs across document, headers, footers, footnotes.
pub fn patch_docx_texts<F>(src: &Path, dst: &Path, mut translate_fn: F) -> Result<PatchReport>
where
    F: FnMut(&str) -> String,
{
    patch_ooxml_archive(src, dst, is_docx_text_part, |part, bytes| {
        patch_xml_part(part, bytes, |xot, doc| {
            let targets: Vec<Node> = xot
                .descendants(doc)
                .filter(|&n| is_element_named(xot, n, WORD_NS, "t"))
                .collect();
            let mut count = 0usize;
            for node in targets {
                let orig = extract_direct_text(xot, node);
                if !is_translatable_text(&orig) {
                    continue;
                }
                let translated = translate_fn(&orig);
                if translated != orig {
                    set_element_text(xot, node, &translated, true)?;
                    count += 1;
                }
            }
            Ok(count)
        })
    })
}

/// PoC round-trip patcher for PPTX: transforms `<a:t>` text runs across slides and notes (including group shapes & tables).
pub fn patch_pptx_texts<F>(src: &Path, dst: &Path, mut translate_fn: F) -> Result<PatchReport>
where
    F: FnMut(&str) -> String,
{
    patch_ooxml_archive(src, dst, is_pptx_text_part, |part, bytes| {
        patch_xml_part(part, bytes, |xot, doc| {
            let targets: Vec<Node> = xot
                .descendants(doc)
                .filter(|&n| is_element_named(xot, n, DRAWING_NS, "t"))
                .collect();
            let mut count = 0usize;
            for node in targets {
                let orig = extract_direct_text(xot, node);
                if !is_translatable_text(&orig) {
                    continue;
                }
                let translated = translate_fn(&orig);
                if translated != orig {
                    set_element_text(xot, node, &translated, false)?;
                    count += 1;
                }
            }
            Ok(count)
        })
    })
}

/// PoC round-trip patcher for XLSX:
/// - Translates `<t>` nodes in `xl/sharedStrings.xml` and `xl/comments*.xml`
/// - Translates `<c t="inlineStr"><is><t>` cells in worksheets while strictly preserving formulas (`<f>`),
///   numbers, styles (`s` attributes), fills, and all non-text archive parts verbatim!
pub fn patch_xlsx_texts<F>(src: &Path, dst: &Path, mut translate_fn: F) -> Result<PatchReport>
where
    F: FnMut(&str) -> String,
{
    patch_ooxml_archive(src, dst, is_xlsx_text_part, |part, bytes| {
        patch_xml_part(part, bytes, |xot, doc| {
            let mut count = 0usize;
            if part == "xl/sharedStrings.xml" || part.starts_with("xl/comments") {
                let targets: Vec<Node> = xot
                    .descendants(doc)
                    .filter(|&n| is_element_named(xot, n, SPREADSHEET_NS, "t"))
                    .collect();
                for node in targets {
                    let orig = extract_direct_text(xot, node);
                    if !is_translatable_text(&orig) || orig.trim_start().starts_with('=') {
                        continue;
                    }
                    let translated = translate_fn(&orig);
                    if translated != orig {
                        set_element_text(xot, node, &translated, true)?;
                        count += 1;
                    }
                }
            } else if part.starts_with("xl/worksheets/sheet") {
                let t_attr = xot.name("t");
                let cells: Vec<Node> = xot
                    .descendants(doc)
                    .filter(|&n| is_element_named(xot, n, SPREADSHEET_NS, "c"))
                    .collect();
                for cell in cells {
                    let has_formula = xot
                        .children(cell)
                        .any(|ch| is_element_named(xot, ch, SPREADSHEET_NS, "f"));
                    if has_formula {
                        continue;
                    }
                    let cell_type = t_attr
                        .and_then(|attr| xot.attributes(cell).get(attr))
                        .map_or("", String::as_str);
                    if cell_type != "inlineStr" {
                        continue;
                    }
                    let t_nodes: Vec<Node> = xot
                        .descendants(cell)
                        .filter(|&n| is_element_named(xot, n, SPREADSHEET_NS, "t"))
                        .collect();
                    for node in t_nodes {
                        let orig = extract_direct_text(xot, node);
                        if !is_translatable_text(&orig) || orig.trim_start().starts_with('=') {
                            continue;
                        }
                        let translated = translate_fn(&orig);
                        if translated != orig {
                            set_element_text(xot, node, &translated, true)?;
                            count += 1;
                        }
                    }
                }
            }
            Ok(count)
        })
    })
}

/// Extracts all text strings from target XML parts of an OOXML archive (useful for tests & inspect).
pub fn extract_ooxml_texts(
    src: &Path,
    ns: &str,
    should_read: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
    let mut archive = ZipArchive::new(File::open(src)?)?;
    let mut texts = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();
        if !should_read(&name) {
            continue;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        let (xot, doc) = parse_xml(&buf, &name)?;
        for node in xot.descendants(doc) {
            if is_element_named(&xot, node, ns, "t") {
                let s = extract_direct_text(&xot, node);
                if !s.is_empty() {
                    texts.push(s);
                }
            }
        }
    }
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn workspace_golden_input(filename: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/golden/inputs")
            .join(filename)
    }

    #[test]
    fn roundtrip_docx_pptx_xlsx_golden_inputs_if_present() {
        let dir = tempdir().unwrap();

        let docx_in = workspace_golden_input("sample.docx");
        if docx_in.is_file() {
            let docx_out = dir.path().join("patched.docx");
            let report = patch_docx_texts(&docx_in, &docx_out, |s| format!("[VI] {s}")).unwrap();
            assert!(
                report.patched_parts >= 2,
                "expected document + header patched: {report:?}"
            );
            assert!(report.raw_copied_parts > 0);
            assert!(report.texts_updated >= 6);
            let texts = extract_ooxml_texts(&docx_out, WORD_NS, is_docx_text_part).unwrap();
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("[VI] Architecture Specification"))
            );
            assert!(texts.iter().any(|t| t.contains("[VI] Confidential Header")));
            assert!(texts.iter().any(|t| t.contains("[VI] Official Website")));
        }

        let pptx_in = workspace_golden_input("sample.pptx");
        if pptx_in.is_file() {
            let pptx_out = dir.path().join("patched.pptx");
            let report = patch_pptx_texts(&pptx_in, &pptx_out, |s| format!("[VI] {s}")).unwrap();
            assert!(
                report.patched_parts >= 2,
                "expected slide + notes patched: {report:?}"
            );
            assert!(report.raw_copied_parts > 0);
            let texts = extract_ooxml_texts(&pptx_out, DRAWING_NS, is_pptx_text_part).unwrap();
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("[VI] Quarterly Product Roadmap"))
            );
            assert!(texts.iter().any(|t| t.contains("[VI] Grouped Shape Text")));
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("[VI] Remember to demo live PDF redaction."))
            );
        }

        let xlsx_in = workspace_golden_input("sample.xlsx");
        if xlsx_in.is_file() {
            let xlsx_out = dir.path().join("patched.xlsx");
            let report = patch_xlsx_texts(&xlsx_in, &xlsx_out, |s| format!("[VI] {s}")).unwrap();
            assert!(
                report.patched_parts >= 1,
                "expected xlsx parts patched: {report:?}"
            );
            assert!(report.raw_copied_parts > 0);
            let texts = extract_ooxml_texts(&xlsx_out, SPREADSHEET_NS, is_xlsx_text_part).unwrap();
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("[VI] Project Specification"))
            );
            assert!(texts.iter().any(|t| t.contains("[VI] Database Migration")));
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("[VI] Review header before publishing"))
            );
            assert!(
                !texts.iter().any(|t| t.contains("SUM(")),
                "Formulas must never be patched as text"
            );
        }
    }
}

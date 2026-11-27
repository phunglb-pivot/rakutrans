//! Microsoft Excel (`.xlsx`) lossless XML translator over `ooxml-patch`.
//!
//! Preserves all formulas (including array formulas), styles, fills, fonts, column widths,
//! merged cells, chartsheets, comments, rich-text cells, and supports lossless bilingual mode
//! (cloning original worksheets to `*_Orig` tabs while preserving untouched original shared strings).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use ooxml_patch::{
    CONTENT_TYPES_NS, PKG_REL_NS, REL_NS, SPREADSHEET_NS, extract_direct_text, find_direct_child,
    find_direct_children, get_attr, is_element_named, list_archive_entries, parse_relationships,
    parse_xml, read_archive_entry, read_matching_entries, resolve_rel_target, serialize_xml,
    set_element_text, write_patched_ooxml_archive,
};
use rakutrans_core::{
    RakuTransError, Result, get_smart_output_path, safe_save_file, should_translate_text,
};
use rakutrans_llm::BoxFuture;
use xot::{Node, Xot};

use crate::translator::{DocumentTranslator, InspectInfo, TranslateRequest, TranslationContext};

const EXCEL_SHEET_TITLE_MAX_LEN: usize = 31;
const ARCHIVE_SHEET_SUFFIX: &str = "_Orig";
const ARCHIVE_PREFIX_MAX_LEN: usize = EXCEL_SHEET_TITLE_MAX_LEN - ARCHIVE_SHEET_SUFFIX.len();
const WORKSHEET_REL_TYPE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet";
const WORKSHEET_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";

#[derive(Debug, Clone)]
struct WorksheetMeta {
    name: String,
    part_path: String,
}

#[derive(Debug)]
struct WorkbookLayout {
    worksheets: Vec<WorksheetMeta>,
    all_sheet_names: HashSet<String>,
    max_sheet_id: u32,
    uses_leading_slash_targets: bool,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Generates a unique `<= 31`-char archive worksheet title avoiding prefix collisions.
pub fn unique_orig_sheet_title(sheet_name: &str, existing_names: &HashSet<String>) -> String {
    let base = format!(
        "{}{ARCHIVE_SHEET_SUFFIX}",
        truncate_chars(sheet_name, ARCHIVE_PREFIX_MAX_LEN)
    );
    if !existing_names.contains(&base) {
        return base;
    }
    let mut idx = 1usize;
    loop {
        let suffix = format!("{ARCHIVE_SHEET_SUFFIX}_{idx}");
        let prefix_len = EXCEL_SHEET_TITLE_MAX_LEN
            .saturating_sub(suffix.len())
            .max(1);
        let candidate = format!("{}{suffix}", truncate_chars(sheet_name, prefix_len));
        if !existing_names.contains(&candidate) {
            return candidate;
        }
        idx += 1;
    }
}

/// Extracts plain text from an OOXML `<si>`, `<is>`, or `<text>` rich-text container,
/// skipping `<rPh>` phonetic runs.
fn extract_spreadsheet_text_container(xot: &Xot, container: Node) -> String {
    let mut out = String::new();
    for child in xot.children(container) {
        if is_element_named(xot, child, SPREADSHEET_NS, "t") {
            out.push_str(&extract_direct_text(xot, child));
        } else if is_element_named(xot, child, SPREADSHEET_NS, "r") {
            for r_child in xot.children(child) {
                if is_element_named(xot, r_child, SPREADSHEET_NS, "t") {
                    out.push_str(&extract_direct_text(xot, r_child));
                }
            }
        }
    }
    out
}

/// Replaces all children of `<si>`, `<is>`, or `<text>` with a single clean `<t>` element.
fn replace_spreadsheet_text_container(
    xot: &mut Xot,
    container: Node,
    new_text: &str,
) -> std::result::Result<(), xot::Error> {
    let children: Vec<Node> = xot.children(container).collect();
    for ch in children {
        xot.remove(ch)?;
    }
    let ns = xot.add_namespace(SPREADSHEET_NS);
    let t_name = xot.add_name_ns("t", ns);
    let t_node = xot.new_element(t_name);
    set_element_text(xot, t_node, new_text, true)?;
    xot.append(container, t_node)?;
    Ok(())
}

fn preserve_outer_ws(orig: &str, translated_trimmed: &str) -> String {
    let leading_len = orig.len() - orig.trim_start().len();
    let trailing_start = orig.trim_end().len();
    let prefix = &orig[..leading_len];
    let suffix = &orig[trailing_start..];
    format!("{prefix}{translated_trimmed}{suffix}")
}

fn load_workbook_layout(file_path: &Path) -> ooxml_patch::Result<WorkbookLayout> {
    let wb_bytes = read_archive_entry(file_path, "xl/workbook.xml")?.ok_or_else(|| {
        ooxml_patch::OoxmlError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing xl/workbook.xml in XLSX archive",
        ))
    })?;
    let rels_bytes =
        read_archive_entry(file_path, "xl/_rels/workbook.xml.rels")?.ok_or_else(|| {
            ooxml_patch::OoxmlError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "Missing xl/_rels/workbook.xml.rels in XLSX archive",
            ))
        })?;

    let rels = parse_relationships(&rels_bytes, "xl/_rels/workbook.xml.rels")?;
    let mut uses_leading_slash_targets = false;
    let mut rel_map: HashMap<String, (String, String)> = HashMap::new();
    for r in rels {
        if r.rel_type.ends_with("/worksheet") && r.target.starts_with('/') {
            uses_leading_slash_targets = true;
        }
        let resolved = resolve_rel_target("xl", &r.target);
        rel_map.insert(r.id, (r.rel_type, resolved));
    }

    let (xot, doc) = parse_xml(&wb_bytes, "xl/workbook.xml")?;
    let mut worksheets = Vec::new();
    let mut all_sheet_names = HashSet::new();
    let mut max_sheet_id = 0u32;

    for node in xot.descendants(doc) {
        if !is_element_named(&xot, node, SPREADSHEET_NS, "sheet") {
            continue;
        }
        let name = get_attr(&xot, node, None, "name").unwrap_or_default();
        if let Some(id_str) = get_attr(&xot, node, None, "sheetId")
            && let Ok(parsed_id) = id_str.parse::<u32>()
        {
            max_sheet_id = max_sheet_id.max(parsed_id);
        }
        if !name.is_empty() {
            all_sheet_names.insert(name.clone());
        }
        if let Some(rid) = get_attr(&xot, node, Some(REL_NS), "id")
            && let Some((rel_type, part_path)) = rel_map.get(&rid)
            && rel_type.ends_with("/worksheet")
        {
            worksheets.push(WorksheetMeta {
                name,
                part_path: part_path.clone(),
            });
        }
    }

    Ok(WorkbookLayout {
        worksheets,
        all_sheet_names,
        max_sheet_id,
        uses_leading_slash_targets,
    })
}

fn load_shared_strings(file_path: &Path) -> ooxml_patch::Result<(Option<Vec<u8>>, Vec<String>)> {
    let Some(bytes) = read_archive_entry(file_path, "xl/sharedStrings.xml")? else {
        return Ok((None, Vec::new()));
    };
    let (xot, doc) = parse_xml(&bytes, "xl/sharedStrings.xml")?;
    let mut strings = Vec::new();
    if let Ok(root) = xot.document_element(doc) {
        for si in find_direct_children(&xot, root, SPREADSHEET_NS, "si") {
            strings.push(extract_spreadsheet_text_container(&xot, si));
        }
    }
    Ok((Some(bytes), strings))
}

fn is_comment_part(name: &str) -> bool {
    name.starts_with("xl/comments") && name.ends_with(".xml")
}

/// Cleans a cloned worksheet XML for bilingual archive tabs: deselects tab and drops dangling
/// drawing/table/comment references that belong strictly to the primary worksheet's `.rels`.
fn sanitize_cloned_orig_worksheet(bytes: &[u8], part_name: &str) -> ooxml_patch::Result<Vec<u8>> {
    let (mut xot, doc) = parse_xml(bytes, part_name)?;

    // Remove tabSelected attribute from <sheetView>
    let sheet_views: Vec<Node> = xot
        .descendants(doc)
        .filter(|&n| is_element_named(&xot, n, SPREADSHEET_NS, "sheetView"))
        .collect();
    if let Some(tab_sel_attr) = xot.name("tabSelected") {
        for sv in sheet_views {
            xot.remove_attribute(sv, tab_sel_attr);
        }
    }

    // Remove relationship-dependent children from <worksheet> root
    if let Ok(root) = xot.document_element(doc) {
        let to_remove: Vec<Node> = xot
            .children(root)
            .filter(|&ch| {
                let Some(el) = xot.element(ch) else {
                    return false;
                };
                let (local, ns) = xot.name_ns_str(el.name());
                ns == SPREADSHEET_NS
                    && matches!(
                        local,
                        "legacyDrawing"
                            | "legacyDrawingHF"
                            | "drawing"
                            | "tableParts"
                            | "oleObjects"
                            | "controls"
                    )
            })
            .collect();
        for node in to_remove {
            xot.remove(node)
                .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
                    part: part_name.to_owned(),
                    source,
                })?;
        }
    }

    serialize_xml(&xot, doc, part_name)
}

fn max_trailing_number(items: impl Iterator<Item = String>, prefix: &str, suffix: &str) -> u32 {
    let mut best = 0u32;
    for s in items {
        if let Some(rest) = s.strip_prefix(prefix)
            && let Some(num_str) = rest.strip_suffix(suffix)
            && let Ok(n) = num_str.parse::<u32>()
        {
            best = best.max(n);
        }
    }
    best
}

struct ClonedSheetRegistration {
    title: String,
    sheet_id: u32,
    rel_id: String,
    part_path: String,
    rel_target: String,
}

fn update_workbook_for_bilingual(
    wb_bytes: &[u8],
    clones: &[ClonedSheetRegistration],
) -> ooxml_patch::Result<Vec<u8>> {
    let (mut xot, doc) = parse_xml(wb_bytes, "xl/workbook.xml")?;
    let ss_ns = xot.add_namespace(SPREADSHEET_NS);
    let rel_ns = xot.add_namespace(REL_NS);
    let r_prefix = xot.add_prefix("r");

    let root = xot
        .document_element(doc)
        .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
            part: "xl/workbook.xml".to_owned(),
            source,
        })?;
    let sheets_el = find_direct_child(&xot, root, SPREADSHEET_NS, "sheets").ok_or_else(|| {
        ooxml_patch::OoxmlError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing <sheets> in xl/workbook.xml",
        ))
    })?;

    let sheet_name = xot.add_name_ns("sheet", ss_ns);
    let attr_name = xot.add_name("name");
    let attr_sheet_id = xot.add_name("sheetId");
    let attr_state = xot.add_name("state");
    let attr_r_id = xot.add_name_ns("id", rel_ns);

    for clone in clones {
        let sheet_el = xot.new_element(sheet_name);
        xot.namespaces_mut(sheet_el).insert(r_prefix, rel_ns);
        {
            let mut attrs = xot.attributes_mut(sheet_el);
            attrs.insert(attr_name, clone.title.clone());
            attrs.insert(attr_sheet_id, clone.sheet_id.to_string());
            attrs.insert(attr_state, "visible".to_owned());
            attrs.insert(attr_r_id, clone.rel_id.clone());
        }
        xot.append(sheets_el, sheet_el)
            .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
                part: "xl/workbook.xml".to_owned(),
                source,
            })?;
    }

    serialize_xml(&xot, doc, "xl/workbook.xml")
}

fn update_workbook_rels_for_bilingual(
    rels_bytes: &[u8],
    clones: &[ClonedSheetRegistration],
) -> ooxml_patch::Result<Vec<u8>> {
    let (mut xot, doc) = parse_xml(rels_bytes, "xl/_rels/workbook.xml.rels")?;
    let pkg_ns = xot.add_namespace(PKG_REL_NS);
    let rel_el_name = xot.add_name_ns("Relationship", pkg_ns);
    let attr_id = xot.add_name("Id");
    let attr_type = xot.add_name("Type");
    let attr_target = xot.add_name("Target");

    let root = xot
        .document_element(doc)
        .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
            part: "xl/_rels/workbook.xml.rels".to_owned(),
            source,
        })?;

    for clone in clones {
        let rel_el = xot.new_element(rel_el_name);
        {
            let mut attrs = xot.attributes_mut(rel_el);
            attrs.insert(attr_id, clone.rel_id.clone());
            attrs.insert(attr_type, WORKSHEET_REL_TYPE.to_owned());
            attrs.insert(attr_target, clone.rel_target.clone());
        }
        xot.append(root, rel_el)
            .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
                part: "xl/_rels/workbook.xml.rels".to_owned(),
                source,
            })?;
    }

    serialize_xml(&xot, doc, "xl/_rels/workbook.xml.rels")
}

fn update_content_types_for_bilingual(
    ct_bytes: &[u8],
    clones: &[ClonedSheetRegistration],
) -> ooxml_patch::Result<Vec<u8>> {
    let (mut xot, doc) = parse_xml(ct_bytes, "[Content_Types].xml")?;
    let ct_ns = xot.add_namespace(CONTENT_TYPES_NS);
    let override_name = xot.add_name_ns("Override", ct_ns);
    let attr_part = xot.add_name("PartName");
    let attr_type = xot.add_name("ContentType");

    let root = xot
        .document_element(doc)
        .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
            part: "[Content_Types].xml".to_owned(),
            source,
        })?;

    for clone in clones {
        let ov = xot.new_element(override_name);
        {
            let mut attrs = xot.attributes_mut(ov);
            attrs.insert(attr_part, format!("/{}", clone.part_path));
            attrs.insert(attr_type, WORKSHEET_CONTENT_TYPE.to_owned());
        }
        xot.append(root, ov)
            .map_err(|source| ooxml_patch::OoxmlError::XmlOp {
                part: "[Content_Types].xml".to_owned(),
                source,
            })?;
    }

    serialize_xml(&xot, doc, "[Content_Types].xml")
}

/// Translates Microsoft Excel (`.xlsx`) workbooks via lossless OOXML ZIP+XML patching.
/// Supports optional bilingual sheet export (`*_Orig` archive tabs).
#[derive(Debug, Default, Clone, Copy)]
pub struct ExcelTranslator;

impl ExcelTranslator {
    /// Returns `true` if a cell string value represents translatable human text (ignoring formulas/numbers).
    pub fn should_translate_cell(value: &str) -> bool {
        should_translate_text(value, true)
    }

    /// Inspects an Excel workbook to report worksheet count, sheet names, translatable cells,
    /// unique strings, character counts, and formula count.
    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("excel", "File not found");
        }
        let layout = match load_workbook_layout(file_path) {
            Ok(l) => l,
            Err(e) => return InspectInfo::error("excel", e.to_string()),
        };
        let (_, shared_strings) = match load_shared_strings(file_path) {
            Ok(s) => s,
            Err(e) => return InspectInfo::error("excel", e.to_string()),
        };

        let sheet_names: Vec<String> = layout.worksheets.iter().map(|w| w.name.clone()).collect();
        let mut translatable_cells = 0usize;
        let mut formula_count = 0usize;
        let mut total_chars = 0usize;
        let mut unique_set: HashSet<String> = HashSet::new();

        for ws in &layout.worksheets {
            let Some(ws_bytes) = (match read_archive_entry(file_path, &ws.part_path) {
                Ok(b) => b,
                Err(e) => return InspectInfo::error("excel", e.to_string()),
            }) else {
                continue;
            };
            let (xot, doc) = match parse_xml(&ws_bytes, &ws.part_path) {
                Ok(v) => v,
                Err(e) => return InspectInfo::error("excel", e.to_string()),
            };

            for node in xot.descendants(doc) {
                if !is_element_named(&xot, node, SPREADSHEET_NS, "c") {
                    continue;
                }
                if find_direct_child(&xot, node, SPREADSHEET_NS, "f").is_some() {
                    formula_count += 1;
                    continue;
                }
                let cell_type = get_attr(&xot, node, None, "t");
                let text_opt = match cell_type.as_deref() {
                    Some("s") => find_direct_child(&xot, node, SPREADSHEET_NS, "v")
                        .and_then(|v| extract_direct_text(&xot, v).trim().parse::<usize>().ok())
                        .and_then(|idx| shared_strings.get(idx).cloned()),
                    Some("inlineStr") => find_direct_child(&xot, node, SPREADSHEET_NS, "is")
                        .map(|is_el| extract_spreadsheet_text_container(&xot, is_el)),
                    Some("str") => find_direct_child(&xot, node, SPREADSHEET_NS, "v")
                        .map(|v| extract_direct_text(&xot, v)),
                    _ => None,
                };
                if let Some(val) = text_opt
                    && should_translate_text(&val, true)
                {
                    let trimmed = val.trim();
                    translatable_cells += 1;
                    total_chars += trimmed.chars().count();
                    unique_set.insert(trimmed.to_owned());
                }
            }
        }

        let unique_char_count: usize = unique_set.iter().map(|t| t.chars().count()).sum();
        let mut info = InspectInfo::new("excel");
        info.sheet_count = Some(sheet_names.len());
        info.sheet_names = Some(sheet_names);
        info.translatable_cells = Some(translatable_cells);
        info.unique_texts = Some(unique_set.len());
        info.char_count = Some(total_chars);
        info.unique_char_count = Some(unique_char_count);
        info.formula_count = Some(formula_count);
        info
    }
}

impl DocumentTranslator for ExcelTranslator {
    fn supports_bilingual(&self) -> bool {
        true
    }

    fn inspect_file(&self, file_path: &Path) -> InspectInfo {
        Self::inspect(file_path)
    }

    fn process_file<'a>(
        &'a self,
        ctx: &'a TranslationContext,
        req: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<PathBuf>> {
        Box::pin(async move {
            if !req.file_path.exists() {
                return Err(RakuTransError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("File not found: {}", req.file_path.display()),
                )));
            }

            let (target_lang, source_lang, options) =
                ctx.resolve_params(req, self.supports_bilingual());
            let is_bilingual = options.bilingual_mode;

            TranslationContext::report_progress(
                req.progress.as_ref(),
                0,
                &ctx.t("progress_loading_excel"),
            );

            let layout = load_workbook_layout(&req.file_path)
                .map_err(|e| RakuTransError::InvalidInput(format!("Failed to read XLSX: {e}")))?;
            let (shared_strings_bytes, shared_strings) = load_shared_strings(&req.file_path)
                .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
            let comment_parts = read_matching_entries(&req.file_path, is_comment_part)
                .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;

            // Load worksheet bytes once
            let mut worksheet_bytes: Vec<(WorksheetMeta, Vec<u8>)> = Vec::new();
            for ws in &layout.worksheets {
                if let Some(bytes) = read_archive_entry(&req.file_path, &ws.part_path)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
                {
                    worksheet_bytes.push((ws.clone(), bytes));
                }
            }

            // Phase 1: scan translatable cells (sharedStrings + inlineStr + str) and comments
            let mut total_cells_and_comments = 0usize;
            let mut referenced_si_indices: HashSet<usize> = HashSet::new();
            let mut seen_unique: HashSet<String> = HashSet::new();
            let mut unique_texts: Vec<String> = Vec::new();

            for (ws, bytes) in &worksheet_bytes {
                let (xot, doc) = parse_xml(bytes, &ws.part_path)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                for node in xot.descendants(doc) {
                    if !is_element_named(&xot, node, SPREADSHEET_NS, "c") {
                        continue;
                    }
                    if find_direct_child(&xot, node, SPREADSHEET_NS, "f").is_some() {
                        continue;
                    }
                    let cell_type = get_attr(&xot, node, None, "t");
                    let val_opt = match cell_type.as_deref() {
                        Some("s") => find_direct_child(&xot, node, SPREADSHEET_NS, "v")
                            .and_then(|v| extract_direct_text(&xot, v).trim().parse::<usize>().ok())
                            .and_then(|idx| {
                                let text = shared_strings.get(idx)?;
                                if should_translate_text(text, true) {
                                    referenced_si_indices.insert(idx);
                                    Some(text.clone())
                                } else {
                                    None
                                }
                            }),
                        Some("inlineStr") => find_direct_child(&xot, node, SPREADSHEET_NS, "is")
                            .map(|is_el| extract_spreadsheet_text_container(&xot, is_el))
                            .filter(|s| should_translate_text(s, true)),
                        Some("str") => find_direct_child(&xot, node, SPREADSHEET_NS, "v")
                            .map(|v| extract_direct_text(&xot, v))
                            .filter(|s| should_translate_text(s, true)),
                        _ => None,
                    };
                    if let Some(val) = val_opt {
                        total_cells_and_comments += 1;
                        let trimmed = val.trim().to_owned();
                        if seen_unique.insert(trimmed.clone()) {
                            unique_texts.push(trimmed);
                        }
                    }
                }
            }

            for (part_name, bytes) in &comment_parts {
                let (xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                for node in xot.descendants(doc) {
                    if !is_element_named(&xot, node, SPREADSHEET_NS, "comment") {
                        continue;
                    }
                    if let Some(text_el) = find_direct_child(&xot, node, SPREADSHEET_NS, "text") {
                        let raw = extract_spreadsheet_text_container(&xot, text_el);
                        if should_translate_text(&raw, false) {
                            total_cells_and_comments += 1;
                            let trimmed = raw.trim().to_owned();
                            if seen_unique.insert(trimmed.clone()) {
                                unique_texts.push(trimmed);
                            }
                        }
                    }
                }
            }

            if total_cells_and_comments == 0 {
                let target_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    Some(".xlsx"),
                    is_bilingual,
                    req.custom_output_path.as_deref(),
                );
                let empty = HashMap::new();
                let saved = safe_save_file(
                    |p| {
                        write_patched_ooxml_archive(&req.file_path, p, &empty, &[])
                            .map(|_| ())
                            .map_err(|e| io::Error::other(e.to_string()))
                    },
                    &target_path,
                )?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_excel"),
                );
                return Ok(saved);
            }

            let unique_count = unique_texts.len();
            let duplicate_saved = total_cells_and_comments.saturating_sub(unique_count);
            let unique_s = unique_count.to_string();
            let dedup_s = duplicate_saved.to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                5,
                &ctx.t_fmt(
                    "progress_dedup_excel",
                    &[("unique", &unique_s), ("dedup", &dedup_s)],
                ),
            );

            // Phase 2: async concurrent batch translation with cache
            let translation_map = ctx
                .translate_unique_texts(
                    &unique_texts,
                    &target_lang,
                    &source_lang,
                    &options,
                    req.progress.as_ref(),
                    10,
                    80,
                    duplicate_saved,
                    &req.cancel,
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
            let mut additions: Vec<(String, Vec<u8>)> = Vec::new();

            // Phase 3A: Bilingual worksheet cloning (before mutating primary sheets)
            if is_bilingual {
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    90,
                    &ctx.t("progress_bilingual_excel"),
                );

                let archive_entries = list_archive_entries(&req.file_path)
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let sheet_file_start =
                    max_trailing_number(archive_entries.into_iter(), "xl/worksheets/sheet", ".xml")
                        + 1;

                let rels_bytes = read_archive_entry(&req.file_path, "xl/_rels/workbook.xml.rels")
                    .map_err(|e| RakuTransError::Other(e.to_string()))?
                    .ok_or_else(|| {
                        RakuTransError::InvalidInput(
                            "Missing xl/_rels/workbook.xml.rels".to_owned(),
                        )
                    })?;
                let existing_rels = parse_relationships(&rels_bytes, "xl/_rels/workbook.xml.rels")
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let rel_start =
                    max_trailing_number(existing_rels.into_iter().map(|r| r.id), "rId", "") + 1;

                let mut existing_names = layout.all_sheet_names.clone();
                let sheet_id_start = layout.max_sheet_id + 1;
                let mut registrations: Vec<ClonedSheetRegistration> = Vec::new();

                for (offset, (ws, orig_bytes)) in worksheet_bytes.iter().enumerate() {
                    let offset_u32 = offset as u32;
                    let sheet_file_num = sheet_file_start + offset_u32;
                    let rel_num = rel_start + offset_u32;
                    let sheet_id = sheet_id_start + offset_u32;

                    let new_title = unique_orig_sheet_title(&ws.name, &existing_names);
                    existing_names.insert(new_title.clone());

                    let part_path = format!("xl/worksheets/sheet{sheet_file_num}.xml");
                    let rel_target = if layout.uses_leading_slash_targets {
                        format!("/{part_path}")
                    } else {
                        format!("worksheets/sheet{sheet_file_num}.xml")
                    };
                    let rel_id = format!("rId{rel_num}");

                    let cleaned_xml = sanitize_cloned_orig_worksheet(orig_bytes, &part_path)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                    additions.push((part_path.clone(), cleaned_xml));

                    registrations.push(ClonedSheetRegistration {
                        title: new_title,
                        sheet_id,
                        rel_id,
                        part_path,
                        rel_target,
                    });
                }

                let wb_bytes = read_archive_entry(&req.file_path, "xl/workbook.xml")
                    .map_err(|e| RakuTransError::Other(e.to_string()))?
                    .ok_or_else(|| {
                        RakuTransError::InvalidInput("Missing xl/workbook.xml".to_owned())
                    })?;
                let ct_bytes = read_archive_entry(&req.file_path, "[Content_Types].xml")
                    .map_err(|e| RakuTransError::Other(e.to_string()))?
                    .ok_or_else(|| {
                        RakuTransError::InvalidInput("Missing [Content_Types].xml".to_owned())
                    })?;

                replacements.insert(
                    "xl/workbook.xml".to_owned(),
                    update_workbook_for_bilingual(&wb_bytes, &registrations)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?,
                );
                replacements.insert(
                    "xl/_rels/workbook.xml.rels".to_owned(),
                    update_workbook_rels_for_bilingual(&rels_bytes, &registrations)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?,
                );
                replacements.insert(
                    "[Content_Types].xml".to_owned(),
                    update_content_types_for_bilingual(&ct_bytes, &registrations)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?,
                );
            }

            let total_s = total_cells_and_comments.to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                92,
                &ctx.t_fmt("progress_injecting_excel", &[("total", &total_s)]),
            );

            // Phase 3B: Patch xl/sharedStrings.xml
            // In non-bilingual mode: update referenced <si> entries in-place.
            // In bilingual mode: append new <si> entries so cloned *_Orig sheets keep original text!
            let mut remapped_si: HashMap<usize, usize> = HashMap::new();
            if let Some(ss_bytes) = &shared_strings_bytes
                && !referenced_si_indices.is_empty()
            {
                let (mut xot, doc) = parse_xml(ss_bytes, "xl/sharedStrings.xml")
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let root = xot
                    .document_element(doc)
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let si_nodes = find_direct_children(&xot, root, SPREADSHEET_NS, "si");
                let mut modified_ss = false;

                if !is_bilingual {
                    for (idx, &si_node) in si_nodes.iter().enumerate() {
                        if !referenced_si_indices.contains(&idx) {
                            continue;
                        }
                        let orig = &shared_strings[idx];
                        if let Some(tr) = translation_map.get(orig.trim()) {
                            let final_val = preserve_outer_ws(orig, tr);
                            replace_spreadsheet_text_container(&mut xot, si_node, &final_val)
                                .map_err(|e| RakuTransError::Other(e.to_string()))?;
                            modified_ss = true;
                        }
                    }
                } else {
                    let ns = xot.add_namespace(SPREADSHEET_NS);
                    let si_name = xot.add_name_ns("si", ns);
                    let mut next_idx = si_nodes.len();
                    let mut sorted_refs: Vec<usize> =
                        referenced_si_indices.iter().copied().collect();
                    sorted_refs.sort_unstable();

                    for orig_idx in sorted_refs {
                        let orig = &shared_strings[orig_idx];
                        if let Some(tr) = translation_map.get(orig.trim()) {
                            let final_val = preserve_outer_ws(orig, tr);
                            let new_si = xot.new_element(si_name);
                            replace_spreadsheet_text_container(&mut xot, new_si, &final_val)
                                .map_err(|e| RakuTransError::Other(e.to_string()))?;
                            xot.append(root, new_si)
                                .map_err(|e| RakuTransError::Other(e.to_string()))?;
                            remapped_si.insert(orig_idx, next_idx);
                            next_idx += 1;
                            modified_ss = true;
                        }
                    }

                    if modified_ss {
                        let new_unique = next_idx.to_string();
                        if let Some(u_attr) = xot.name("uniqueCount") {
                            xot.attributes_mut(root).insert(u_attr, new_unique.clone());
                        }
                        if let Some(c_attr) = xot.name("count") {
                            let old_count = xot
                                .attributes(root)
                                .get(c_attr)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(si_nodes.len());
                            let new_count = (old_count + remapped_si.len()).to_string();
                            xot.attributes_mut(root).insert(c_attr, new_count);
                        }
                    }
                }

                if modified_ss {
                    let serialized = serialize_xml(&xot, doc, "xl/sharedStrings.xml")
                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                    replacements.insert("xl/sharedStrings.xml".to_owned(), serialized);
                }
            }

            // Phase 3C: Patch primary worksheets (inlineStr, str, and remapped sharedStrings in bilingual mode)
            for (ws, bytes) in &worksheet_bytes {
                let (mut xot, doc) = parse_xml(bytes, &ws.part_path)
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let cells: Vec<Node> = xot
                    .descendants(doc)
                    .filter(|&n| is_element_named(&xot, n, SPREADSHEET_NS, "c"))
                    .collect();
                let mut modified_ws = false;

                for cell in cells {
                    if find_direct_child(&xot, cell, SPREADSHEET_NS, "f").is_some() {
                        continue;
                    }
                    let cell_type = get_attr(&xot, cell, None, "t");
                    match cell_type.as_deref() {
                        Some("s") if is_bilingual => {
                            if let Some(v_el) = find_direct_child(&xot, cell, SPREADSHEET_NS, "v")
                                && let Ok(orig_idx) =
                                    extract_direct_text(&xot, v_el).trim().parse::<usize>()
                                && let Some(&new_idx) = remapped_si.get(&orig_idx)
                            {
                                set_element_text(&mut xot, v_el, &new_idx.to_string(), false)
                                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                                modified_ws = true;
                            }
                        }
                        Some("inlineStr") => {
                            if let Some(is_el) = find_direct_child(&xot, cell, SPREADSHEET_NS, "is")
                            {
                                let orig = extract_spreadsheet_text_container(&xot, is_el);
                                if should_translate_text(&orig, true)
                                    && let Some(tr) = translation_map.get(orig.trim())
                                {
                                    let final_val = preserve_outer_ws(&orig, tr);
                                    replace_spreadsheet_text_container(&mut xot, is_el, &final_val)
                                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                                    modified_ws = true;
                                }
                            }
                        }
                        Some("str") => {
                            if let Some(v_el) = find_direct_child(&xot, cell, SPREADSHEET_NS, "v") {
                                let orig = extract_direct_text(&xot, v_el);
                                if should_translate_text(&orig, true)
                                    && let Some(tr) = translation_map.get(orig.trim())
                                {
                                    let final_val = preserve_outer_ws(&orig, tr);
                                    set_element_text(&mut xot, v_el, &final_val, true)
                                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                                    modified_ws = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }

                if modified_ws {
                    let serialized = serialize_xml(&xot, doc, &ws.part_path)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                    replacements.insert(ws.part_path.clone(), serialized);
                }
            }

            // Phase 3D: Patch comments
            for (part_name, bytes) in &comment_parts {
                let (mut xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::Other(e.to_string()))?;
                let comments: Vec<Node> = xot
                    .descendants(doc)
                    .filter(|&n| is_element_named(&xot, n, SPREADSHEET_NS, "comment"))
                    .collect();
                let mut modified_comments = false;

                for comment in comments {
                    if let Some(text_el) = find_direct_child(&xot, comment, SPREADSHEET_NS, "text")
                    {
                        let orig = extract_spreadsheet_text_container(&xot, text_el);
                        if should_translate_text(&orig, false)
                            && let Some(tr) = translation_map.get(orig.trim())
                        {
                            let final_val = preserve_outer_ws(&orig, tr);
                            replace_spreadsheet_text_container(&mut xot, text_el, &final_val)
                                .map_err(|e| RakuTransError::Other(e.to_string()))?;
                            modified_comments = true;
                        }
                    }
                }

                if modified_comments {
                    let serialized = serialize_xml(&xot, doc, part_name)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                    replacements.insert(part_name.clone(), serialized);
                }
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                96,
                &ctx.t("progress_saving_excel"),
            );

            let target_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                Some(".xlsx"),
                is_bilingual,
                req.custom_output_path.as_deref(),
            );
            let output_path = safe_save_file(
                |p| {
                    write_patched_ooxml_archive(&req.file_path, p, &replacements, &additions)
                        .map(|_| ())
                        .map_err(|e| io::Error::other(e.to_string()))
                },
                &target_path,
            )?;

            let filename = output_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let note_key = if output_path.file_name() != target_path.file_name() {
                "progress_saved_lock_note"
            } else {
                "progress_saved_to"
            };
            let note = ctx.t_fmt(note_key, &[("filename", filename)]);
            TranslationContext::report_progress(
                req.progress.as_ref(),
                100,
                &ctx.t_fmt("progress_completed_note", &[("note", &note)]),
            );

            Ok(output_path)
        })
    }
}

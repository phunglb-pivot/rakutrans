//! Microsoft PowerPoint (`.pptx`) lossless XML translator over `ooxml-patch`.
//!
//! Preserves slide layouts, nested group shapes, tables (deduplicating merged cells),
//! dynamic `<a:fld>` fields, speaker notes, `<a:br/>` line breaks (never emitting `_x000B_`),
//! and semantic DrawingML inline run formatting (`<sN>` tags).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use ooxml_patch::{
    DRAWING_NS, PRES_NS, REL_NS, extract_direct_text, find_direct_child, find_direct_children,
    get_attr, is_element_named, is_pptx_text_part, parse_relationships, parse_xml,
    read_archive_entry, read_matching_entries, resolve_rel_target, serialize_xml, set_element_text,
    write_patched_ooxml_archive,
};
use rakutrans_core::{
    RakuTransError, Result, build_inline_tagged_text, contains_literal_inline_tags,
    count_words_multilingual, get_smart_output_path, parse_inline_tagged_text, safe_save_file,
    should_translate_text, strip_inline_tags,
};
use rakutrans_llm::BoxFuture;
use xot::{Node, Xot};

use crate::translator::{DocumentTranslator, InspectInfo, TranslateRequest, TranslationContext};

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticPptxRunStyle {
    bold: Option<String>,
    italic: Option<String>,
    underline: Option<String>,
    strike: Option<String>,
    sz: Option<String>,
    baseline: Option<String>,
    solid_fill: Option<String>,
    highlight: Option<String>,
    hlink_click: Option<String>,
    typeface: Option<String>,
}

struct PptxStyleGroup {
    sig: SemanticPptxRunStyle,
    r_elems: Vec<Node>,
    text: String,
    has_hl: bool,
    rpr_template: Option<Node>,
}

struct PreparedPptxParagraph {
    p_node: Node,
    query: String,
    groups: Option<Vec<PptxStyleGroup>>,
    prefix: String,
    suffix: String,
}

fn normalize_pptx_text(text: &str) -> String {
    text.replace('\x0b', "\n").replace("\r\n", "\n")
}

fn semantic_pptx_run_style(xot: &Xot, r_elem: Node) -> SemanticPptxRunStyle {
    let Some(rpr) = find_direct_child(xot, r_elem, DRAWING_NS, "rPr") else {
        return SemanticPptxRunStyle {
            bold: None,
            italic: None,
            underline: None,
            strike: None,
            sz: None,
            baseline: None,
            solid_fill: None,
            highlight: None,
            hlink_click: None,
            typeface: None,
        };
    };

    let child_xml = |local: &str| -> Option<String> {
        let el = find_direct_child(xot, rpr, DRAWING_NS, local)?;
        xot.to_string(el).ok()
    };

    let typeface = find_direct_child(xot, rpr, DRAWING_NS, "latin")
        .and_then(|el| get_attr(xot, el, None, "typeface"));

    SemanticPptxRunStyle {
        bold: get_attr(xot, rpr, None, "b"),
        italic: get_attr(xot, rpr, None, "i"),
        underline: get_attr(xot, rpr, None, "u"),
        strike: get_attr(xot, rpr, None, "strike"),
        sz: get_attr(xot, rpr, None, "sz"),
        baseline: get_attr(xot, rpr, None, "baseline"),
        solid_fill: child_xml("solidFill"),
        highlight: child_xml("highlight"),
        hlink_click: child_xml("hlinkClick"),
        typeface,
    }
}

/// Extracts direct `<a:r>` runs and maps `<a:br>` to `\n`, leaving `<a:fld>` untouched.
fn extract_pptx_paragraph_units(xot: &Xot, p_node: Node) -> (String, Vec<(Node, String)>) {
    let mut run_entries: Vec<(Node, String)> = Vec::new();
    let mut pending_br = String::new();
    let mut raw_parts = String::new();

    for child in xot.children(p_node) {
        if is_element_named(xot, child, DRAWING_NS, "r") {
            let mut txt = find_direct_child(xot, child, DRAWING_NS, "t")
                .map(|t_el| normalize_pptx_text(&extract_direct_text(xot, t_el)))
                .unwrap_or_default();
            if !pending_br.is_empty() {
                let mut combined = std::mem::take(&mut pending_br);
                combined.push_str(&txt);
                txt = combined;
            }
            raw_parts.push_str(&txt);
            run_entries.push((child, txt));
        } else if is_element_named(xot, child, DRAWING_NS, "br") {
            raw_parts.push('\n');
            if let Some((_, prev_txt)) = run_entries.last_mut() {
                prev_txt.push('\n');
            } else {
                pending_br.push('\n');
            }
        }
        // <a:fld> (slide numbers, dates) intentionally skipped to preserve dynamic fields
    }

    if !pending_br.is_empty()
        && let Some((_, last_txt)) = run_entries.last_mut()
    {
        last_txt.push_str(&pending_br);
    }

    (raw_parts, run_entries)
}

fn has_translatable_content(xot: &Xot, p_node: Node) -> bool {
    let (raw_text, run_entries) = extract_pptx_paragraph_units(xot, p_node);
    if run_entries.is_empty() && find_direct_child(xot, p_node, DRAWING_NS, "fld").is_some() {
        return false;
    }
    should_translate_text(&raw_text, false)
}

/// Checks if a `<p:sp>` inside a notesSlide is a non-body placeholder (like slide number/image/header/footer).
fn is_non_body_notes_placeholder(xot: &Xot, sp_node: Node) -> bool {
    let Some(nv_sp_pr) = find_direct_child(xot, sp_node, PRES_NS, "nvSpPr") else {
        return false;
    };
    let Some(nv_pr) = find_direct_child(xot, nv_sp_pr, PRES_NS, "nvPr") else {
        return false;
    };
    let Some(ph) = find_direct_child(xot, nv_pr, PRES_NS, "ph") else {
        return false;
    };
    matches!(
        get_attr(xot, ph, None, "type").as_deref(),
        Some("sldNum" | "sldImg" | "hdr" | "ftr" | "dt")
    )
}

/// Collects `<a:p>` paragraphs in a slide or notesSlide part, recursively descending into `<p:grpSp>`
/// and `<a:tbl>` while skipping merged continuation table cells (`hMerge="1"` / `vMerge="1"`).
fn collect_slide_part_paragraphs(part_name: &str, xot: &Xot, doc: Node) -> Vec<Node> {
    let is_notes = part_name.starts_with("ppt/notesSlides/");
    let mut paragraphs = Vec::new();

    fn walk_tx_body(xot: &Xot, tx_body: Node, out: &mut Vec<Node>) {
        for p in find_direct_children(xot, tx_body, DRAWING_NS, "p") {
            out.push(p);
        }
    }

    fn walk_shape_tree(xot: &Xot, container: Node, is_notes: bool, out: &mut Vec<Node>) {
        for child in xot.children(container) {
            if is_element_named(xot, child, PRES_NS, "grpSp") {
                walk_shape_tree(xot, child, is_notes, out);
            } else if is_element_named(xot, child, PRES_NS, "sp") {
                if is_notes && is_non_body_notes_placeholder(xot, child) {
                    continue;
                }
                if let Some(tx_body) = find_direct_child(xot, child, PRES_NS, "txBody") {
                    walk_tx_body(xot, tx_body, out);
                }
            } else if is_element_named(xot, child, PRES_NS, "graphicFrame") {
                // Tables live under graphicFrame -> graphic -> graphicData -> a:tbl -> a:tr -> a:tc -> a:txBody
                for desc in xot.descendants(child) {
                    if !is_element_named(xot, desc, DRAWING_NS, "tc") {
                        continue;
                    }
                    if get_attr(xot, desc, None, "hMerge").as_deref() == Some("1")
                        || get_attr(xot, desc, None, "vMerge").as_deref() == Some("1")
                    {
                        continue;
                    }
                    if let Some(tx_body) = find_direct_child(xot, desc, DRAWING_NS, "txBody") {
                        walk_tx_body(xot, tx_body, out);
                    }
                }
            }
        }
    }

    if let Ok(root) = xot.document_element(doc)
        && let Some(c_sld) = find_direct_child(xot, root, PRES_NS, "cSld")
        && let Some(sp_tree) = find_direct_child(xot, c_sld, PRES_NS, "spTree")
    {
        walk_shape_tree(xot, sp_tree, is_notes, &mut paragraphs);
    }

    paragraphs
}

fn count_top_level_shapes(xot: &Xot, doc: Node) -> usize {
    let Ok(root) = xot.document_element(doc) else {
        return 0;
    };
    let Some(c_sld) = find_direct_child(xot, root, PRES_NS, "cSld") else {
        return 0;
    };
    let Some(sp_tree) = find_direct_child(xot, c_sld, PRES_NS, "spTree") else {
        return 0;
    };
    xot.children(sp_tree)
        .filter(|&n| {
            let Some(el) = xot.element(n) else {
                return false;
            };
            let (local, ns) = xot.name_ns_str(el.name());
            ns == PRES_NS
                && matches!(
                    local,
                    "sp" | "grpSp" | "graphicFrame" | "pic" | "cxnSp" | "contentPart"
                )
        })
        .count()
}

struct OrderedPptxParts {
    slide_order: Vec<String>,
    parts: Vec<(String, Vec<u8>)>,
}

/// Resolves slide and notesSlide XML parts in deterministic presentation order.
fn ordered_pptx_parts(file_path: &Path) -> ooxml_patch::Result<OrderedPptxParts> {
    let all_entries = read_matching_entries(file_path, is_pptx_text_part)?;
    let mut entry_map: HashMap<String, Vec<u8>> = all_entries.into_iter().collect();

    let mut slide_order: Vec<String> = Vec::new();
    if let (Some(pres_bytes), Some(rels_bytes)) = (
        read_archive_entry(file_path, "ppt/presentation.xml")?,
        read_archive_entry(file_path, "ppt/_rels/presentation.xml.rels")?,
    ) {
        let rels = parse_relationships(&rels_bytes, "ppt/_rels/presentation.xml.rels")?;
        let rel_map: HashMap<String, String> = rels
            .into_iter()
            .map(|r| (r.id, resolve_rel_target("ppt", &r.target)))
            .collect();
        if let Ok((xot, doc)) = parse_xml(&pres_bytes, "ppt/presentation.xml") {
            for node in xot.descendants(doc) {
                if is_element_named(&xot, node, PRES_NS, "sldId")
                    && let Some(rid) = get_attr(&xot, node, Some(REL_NS), "id")
                    && let Some(target) = rel_map.get(&rid)
                    && entry_map.contains_key(target)
                {
                    slide_order.push(target.clone());
                }
            }
        }
    }

    if slide_order.is_empty() {
        slide_order = entry_map
            .keys()
            .filter(|k| k.starts_with("ppt/slides/slide"))
            .cloned()
            .collect();
        slide_order.sort();
    }

    let mut ordered: Vec<(String, Vec<u8>)> = Vec::new();
    for slide_part in &slide_order {
        if let Some(bytes) = entry_map.remove(slide_part) {
            ordered.push((slide_part.clone(), bytes));
        }
    }

    let mut remaining: Vec<(String, Vec<u8>)> = entry_map.into_iter().collect();
    remaining.sort_by(|a, b| a.0.cmp(&b.0));
    ordered.extend(remaining);

    Ok(OrderedPptxParts {
        slide_order,
        parts: ordered,
    })
}

fn prepare_pptx_paragraph(xot: &mut Xot, p_node: Node) -> Option<PreparedPptxParagraph> {
    if !has_translatable_content(xot, p_node) {
        return None;
    }

    let (raw_text, run_entries) = extract_pptx_paragraph_units(xot, p_node);
    let leading_len = raw_text.len() - raw_text.trim_start().len();
    let trailing_start = raw_text.trim_end().len();
    let prefix = raw_text[..leading_len].to_owned();
    let suffix = raw_text[trailing_start..].to_owned();

    let non_empty: Vec<(Node, String)> = run_entries
        .into_iter()
        .filter(|(_, txt)| !txt.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Some(PreparedPptxParagraph {
            p_node,
            query: raw_text.trim().to_owned(),
            groups: None,
            prefix,
            suffix,
        });
    }

    let mut raw_groups: Vec<PptxStyleGroup> = Vec::new();
    for (r_el, txt) in non_empty {
        let sig = semantic_pptx_run_style(xot, r_el);
        if let Some(last) = raw_groups.last_mut()
            && last.sig == sig
        {
            last.r_elems.push(r_el);
            last.text.push_str(&txt);
        } else {
            let rpr_node = find_direct_child(xot, r_el, DRAWING_NS, "rPr");
            let has_hl = rpr_node
                .and_then(|rpr| find_direct_child(xot, rpr, DRAWING_NS, "hlinkClick"))
                .is_some();
            let rpr_template = rpr_node.map(|rpr| xot.clone_node(rpr));
            raw_groups.push(PptxStyleGroup {
                sig,
                r_elems: vec![r_el],
                text: txt,
                has_hl,
                rpr_template,
            });
        }
    }

    // Merge whitespace-only boundary groups into adjacent content groups
    let mut groups: Vec<PptxStyleGroup> = Vec::new();
    let mut pending_ws_elems: Vec<Node> = Vec::new();
    let mut pending_ws_text = String::new();

    for mut g in raw_groups {
        if g.text.trim().is_empty() {
            if let Some(last) = groups.last_mut() {
                last.r_elems.extend(g.r_elems);
                last.text.push_str(&g.text);
            } else {
                pending_ws_elems.extend(g.r_elems);
                pending_ws_text.push_str(&g.text);
            }
        } else {
            if !pending_ws_text.is_empty() {
                let mut combined_elems = std::mem::take(&mut pending_ws_elems);
                combined_elems.extend(g.r_elems);
                g.r_elems = combined_elems;

                let mut combined_text = std::mem::take(&mut pending_ws_text);
                combined_text.push_str(&g.text);
                g.text = combined_text;
            }
            groups.push(g);
        }
    }

    if !pending_ws_text.is_empty()
        && let Some(last) = groups.last_mut()
    {
        last.r_elems.extend(pending_ws_elems);
        last.text.push_str(&pending_ws_text);
    }

    if groups.len() < 2 || contains_literal_inline_tags(&raw_text) {
        return Some(PreparedPptxParagraph {
            p_node,
            query: raw_text.trim().to_owned(),
            groups: None,
            prefix,
            suffix,
        });
    }

    if !prefix.is_empty() && groups[0].text.starts_with(&prefix) {
        groups[0].text = groups[0].text[prefix.len()..].to_owned();
    }
    if !suffix.is_empty()
        && let Some(last) = groups.last_mut()
        && last.text.ends_with(&suffix)
    {
        let new_len = last.text.len() - suffix.len();
        last.text.truncate(new_len);
    }

    let pairs: Vec<(usize, &str)> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| (i, g.text.as_str()))
        .collect();
    let tagged_query = build_inline_tagged_text(&pairs);

    Some(PreparedPptxParagraph {
        p_node,
        query: tagged_query,
        groups: Some(groups),
        prefix,
        suffix,
    })
}

fn remove_pptx_br_elements(xot: &mut Xot, p_node: Node) -> std::result::Result<(), xot::Error> {
    let brs = find_direct_children(xot, p_node, DRAWING_NS, "br");
    for br in brs {
        xot.remove(br)?;
    }
    Ok(())
}

fn clear_run_text(xot: &mut Xot, r_elem: Node) -> std::result::Result<(), xot::Error> {
    if let Some(t_el) = find_direct_child(xot, r_elem, DRAWING_NS, "t") {
        set_element_text(xot, t_el, "", false)?;
    }
    Ok(())
}

/// Writes `text` into DrawingML `<a:r>`, splitting `\n` into proper `<a:br/>` + `<a:r>` siblings.
fn set_pptx_run_elem_text_with_breaks(
    xot: &mut Xot,
    r_elem: Node,
    text: &str,
    rpr_template: Option<Node>,
) -> std::result::Result<(), xot::Error> {
    let clean = normalize_pptx_text(text);
    let tpl = rpr_template.or_else(|| {
        find_direct_child(xot, r_elem, DRAWING_NS, "rPr").map(|rpr| xot.clone_node(rpr))
    });

    let a_ns = xot.add_namespace(DRAWING_NS);
    let r_name = xot.add_name_ns("r", a_ns);
    let t_name = xot.add_name_ns("t", a_ns);
    let br_name = xot.add_name_ns("br", a_ns);

    let parts: Vec<&str> = clean.split('\n').collect();
    let t_el = match find_direct_child(xot, r_elem, DRAWING_NS, "t") {
        Some(existing) => existing,
        None => {
            let new_t = xot.new_element(t_name);
            xot.append(r_elem, new_t)?;
            new_t
        }
    };
    set_element_text(xot, t_el, parts[0], false)?;

    if parts.len() <= 1 {
        return Ok(());
    }

    let mut cursor = r_elem;
    for part in &parts[1..] {
        let br_el = xot.new_element(br_name);
        if let Some(tpl_node) = tpl {
            let cloned = xot.clone_node(tpl_node);
            xot.append(br_el, cloned)?;
        }
        xot.insert_after(cursor, br_el)?;

        let new_r = xot.new_element(r_name);
        if let Some(tpl_node) = tpl {
            let cloned = xot.clone_node(tpl_node);
            xot.append(new_r, cloned)?;
        }
        let new_t = xot.new_element(t_name);
        set_element_text(xot, new_t, part, false)?;
        xot.append(new_r, new_t)?;

        xot.insert_after(br_el, new_r)?;
        cursor = new_r;
    }

    Ok(())
}

fn find_primary_run(xot: &Xot, r_elems: &[Node]) -> Option<Node> {
    r_elems
        .iter()
        .copied()
        .find(|&r| {
            find_direct_child(xot, r, DRAWING_NS, "t")
                .is_some_and(|t| !extract_direct_text(xot, t).trim().is_empty())
        })
        .or_else(|| r_elems.first().copied())
}

fn apply_pptx_paragraph_translation(
    xot: &mut Xot,
    prepared: &PreparedPptxParagraph,
    translated_raw: &str,
) -> std::result::Result<(), xot::Error> {
    let mut translated = normalize_pptx_text(translated_raw);
    let r_elems = find_direct_children(xot, prepared.p_node, DRAWING_NS, "r");

    if let Some(groups) = &prepared.groups {
        if let Some(mut segments) = parse_inline_tagged_text(&translated, groups.len()) {
            if let Some((_, first_txt)) = segments.first_mut() {
                *first_txt = format!("{}{}", prepared.prefix, first_txt);
            }
            if let Some((_, last_txt)) = segments.last_mut() {
                last_txt.push_str(&prepared.suffix);
            }

            let order: Vec<usize> = segments.iter().map(|(idx, _)| *idx).collect();
            let standard_order: Vec<usize> = (0..groups.len()).collect();

            // Case 1: Standard order
            if order == standard_order {
                remove_pptx_br_elements(xot, prepared.p_node)?;
                let mut assigned: HashSet<Node> = HashSet::new();
                for (idx, _) in &segments {
                    let g_elems = &groups[*idx].r_elems;
                    assigned.insert(g_elems[0]);
                    for &extra in &g_elems[1..] {
                        clear_run_text(xot, extra)?;
                    }
                }
                for &r_el in &r_elems {
                    if !assigned.contains(&r_el) {
                        clear_run_text(xot, r_el)?;
                    }
                }
                for (idx, seg_text) in &segments {
                    let target_r = groups[*idx].r_elems[0];
                    set_pptx_run_elem_text_with_breaks(
                        xot,
                        target_r,
                        seg_text,
                        groups[*idx].rpr_template,
                    )?;
                }
                return Ok(());
            }

            // Case 2: Reordered target-language grammar without hyperlinks
            let has_hyperlinks = groups.iter().any(|g| g.has_hl);
            let unique_order: HashSet<usize> = order.iter().copied().collect();
            if !has_hyperlinks
                && segments.len() == groups.len()
                && unique_order.len() == groups.len()
            {
                remove_pptx_br_elements(xot, prepared.p_node)?;
                let mut assigned: HashSet<Node> = HashSet::new();
                for (pos, (src_idx, _)) in segments.iter().enumerate() {
                    let slot_elems = &groups[pos].r_elems;
                    let target_r = slot_elems[0];
                    assigned.insert(target_r);
                    for &extra in &slot_elems[1..] {
                        clear_run_text(xot, extra)?;
                    }
                    if let Some(old_rpr) = find_direct_child(xot, target_r, DRAWING_NS, "rPr") {
                        xot.remove(old_rpr)?;
                    }
                    if let Some(tpl_rpr) = groups[*src_idx].rpr_template {
                        let cloned = xot.clone_node(tpl_rpr);
                        xot.prepend(target_r, cloned)?;
                    }
                }
                for &r_el in &r_elems {
                    if !assigned.contains(&r_el) {
                        clear_run_text(xot, r_el)?;
                    }
                }
                for (pos, (src_idx, seg_text)) in segments.iter().enumerate() {
                    let target_r = groups[pos].r_elems[0];
                    set_pptx_run_elem_text_with_breaks(
                        xot,
                        target_r,
                        seg_text,
                        groups[*src_idx].rpr_template,
                    )?;
                }
                return Ok(());
            }

            // Case 3: Safe fallback
            let plain: String = segments.iter().map(|(_, s)| s.as_str()).collect();
            remove_pptx_br_elements(xot, prepared.p_node)?;
            if let Some(target_r) = find_primary_run(xot, &r_elems) {
                for &r_el in &r_elems {
                    if r_el != target_r {
                        clear_run_text(xot, r_el)?;
                    }
                }
                set_pptx_run_elem_text_with_breaks(xot, target_r, &plain, None)?;
            }
            return Ok(());
        }

        translated = strip_inline_tags(&translated);
    }

    let final_text = normalize_pptx_text(&format!(
        "{}{translated}{}",
        prepared.prefix, prepared.suffix
    ));
    remove_pptx_br_elements(xot, prepared.p_node)?;
    if let Some(target_r) = find_primary_run(xot, &r_elems) {
        for &r_el in &r_elems {
            if r_el != target_r {
                clear_run_text(xot, r_el)?;
            }
        }
        set_pptx_run_elem_text_with_breaks(xot, target_r, &final_text, None)?;
    } else {
        let a_ns = xot.add_namespace(DRAWING_NS);
        let r_name = xot.add_name_ns("r", a_ns);
        let new_r = xot.new_element(r_name);
        // Insert before <a:endParaRPr> if present
        if let Some(end_rpr) = find_direct_child(xot, prepared.p_node, DRAWING_NS, "endParaRPr") {
            xot.insert_before(end_rpr, new_r)?;
        } else {
            xot.append(prepared.p_node, new_r)?;
        }
        set_pptx_run_elem_text_with_breaks(xot, new_r, &final_text, None)?;
    }

    Ok(())
}

/// Translates Microsoft PowerPoint (`.pptx`) presentations via lossless OOXML ZIP+XML patching.
#[derive(Debug, Default, Clone, Copy)]
pub struct PptxTranslator;

impl PptxTranslator {
    /// Inspects a `.pptx` file to count slides, shapes, words, characters, and unique segments.
    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("pptx", "File not found");
        }
        let OrderedPptxParts { slide_order, parts } = match ordered_pptx_parts(file_path) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("pptx", e.to_string()),
        };

        let slide_count = slide_order.len();
        let mut shape_count = 0usize;
        let mut total_words = 0usize;
        let mut total_chars = 0usize;
        let mut unique_texts: HashSet<String> = HashSet::new();

        for (part_name, bytes) in parts {
            let (xot, doc) = match parse_xml(&bytes, &part_name) {
                Ok(v) => v,
                Err(e) => return InspectInfo::error("pptx", e.to_string()),
            };

            if part_name.starts_with("ppt/slides/slide") {
                shape_count += count_top_level_shapes(&xot, doc);
            }

            for p_node in collect_slide_part_paragraphs(&part_name, &xot, doc) {
                let (text, _) = extract_pptx_paragraph_units(&xot, p_node);
                if !text.is_empty() {
                    total_words += count_words_multilingual(&text);
                    if has_translatable_content(&xot, p_node) {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            total_chars += trimmed.chars().count();
                            unique_texts.insert(trimmed.to_owned());
                        }
                    }
                }
            }
        }

        let unique_char_count: usize = unique_texts.iter().map(|t| t.chars().count()).sum();
        let mut info = InspectInfo::new("pptx");
        info.slides = Some(slide_count);
        info.shapes = Some(shape_count);
        info.word_count = Some(total_words);
        info.char_count = Some(total_chars);
        info.unique_char_count = Some(unique_char_count);
        info.translatable_segments = Some(unique_texts.len());
        info
    }
}

impl DocumentTranslator for PptxTranslator {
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

            TranslationContext::report_progress(
                req.progress.as_ref(),
                5,
                &ctx.t("progress_reading_pptx"),
            );

            let OrderedPptxParts {
                parts: raw_parts, ..
            } = ordered_pptx_parts(&req.file_path)
                .map_err(|e| RakuTransError::InvalidInput(format!("Failed to read PPTX: {e}")))?;

            // Phase 1: extract unique translation queries
            let mut seen = HashSet::new();
            let mut unique_texts = Vec::new();
            for (part_name, bytes) in &raw_parts {
                let (mut xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                for p_node in collect_slide_part_paragraphs(part_name, &xot, doc) {
                    if let Some(prep) = prepare_pptx_paragraph(&mut xot, p_node)
                        && !prep.query.is_empty()
                        && seen.insert(prep.query.clone())
                    {
                        unique_texts.push(prep.query);
                    }
                }
            }

            if unique_texts.is_empty() {
                let out_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    Some(".pptx"),
                    false,
                    req.custom_output_path.as_deref(),
                );
                let empty_replacements = HashMap::new();
                let saved = safe_save_file(
                    |p| {
                        write_patched_ooxml_archive(&req.file_path, p, &empty_replacements, &[])
                            .map(|_| ())
                            .map_err(|e| io::Error::other(e.to_string()))
                    },
                    &out_path,
                )?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_pptx"),
                );
                return Ok(saved);
            }

            let count_s = unique_texts.len().to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                10,
                &ctx.t_fmt("progress_found_blocks", &[("count", &count_s)]),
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
                    75,
                    0,
                    &req.cancel,
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                90,
                &ctx.t("progress_applying_pptx"),
            );

            // Phase 3: apply translations losslessly
            let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
            for (part_name, bytes) in &raw_parts {
                let (mut xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                let mut part_modified = false;

                for p_node in collect_slide_part_paragraphs(part_name, &xot, doc) {
                    if let Some(prep) = prepare_pptx_paragraph(&mut xot, p_node)
                        && let Some(translated) = translation_map.get(&prep.query)
                    {
                        apply_pptx_paragraph_translation(&mut xot, &prep, translated)
                            .map_err(|e| RakuTransError::Other(e.to_string()))?;
                        part_modified = true;
                    }
                }

                if part_modified {
                    let serialized = serialize_xml(&xot, doc, part_name)
                        .map_err(|e| RakuTransError::Other(e.to_string()))?;
                    replacements.insert(part_name.clone(), serialized);
                }
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                95,
                &ctx.t("progress_saving_pptx"),
            );

            let out_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                Some(".pptx"),
                false,
                req.custom_output_path.as_deref(),
            );
            let saved = safe_save_file(
                |p| {
                    write_patched_ooxml_archive(&req.file_path, p, &replacements, &[])
                        .map(|_| ())
                        .map_err(|e| io::Error::other(e.to_string()))
                },
                &out_path,
            )?;

            let filename = saved
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                100,
                &ctx.t_fmt("progress_saved_file", &[("filename", filename)]),
            );

            Ok(saved)
        })
    }
}

//! Microsoft Word (`.docx`) lossless XML translator over `ooxml-patch`.
//!
//! Preserves paragraphs, tables (including nested tables), content controls (`<w:sdt>`),
//! text boxes (`<w:txbxContent>`), headers/footers, footnotes/endnotes, hyperlinks,
//! soft `<w:br/>` / `<w:tab/>` elements, and semantic inline run formatting (`<sN>` tags).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use ooxml_patch::{
    WORD_NS, extract_direct_text, find_direct_child, get_attr, is_docx_text_part, is_element_named,
    parse_xml, read_matching_entries, serialize_xml, set_element_text, write_patched_ooxml_archive,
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
struct DirectUnit {
    elem: Node,
    run: Option<Node>,
    hyperlink: Option<Node>,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticRunStyle {
    hyperlink: Option<Node>,
    bold: bool,
    italic: bool,
    underline: Option<String>,
    strike: bool,
    color: Option<String>,
    highlight: Option<String>,
    sz: Option<String>,
    vert_align: Option<String>,
    font_name: Option<String>,
}

struct StyleGroup {
    sig: SemanticRunStyle,
    nodes: Vec<Node>,
    runs: Vec<Option<Node>>,
    text: String,
    has_hl: bool,
    rpr_template: Option<Node>,
}

struct PreparedParagraph {
    p_node: Node,
    query: String,
    groups: Option<Vec<StyleGroup>>,
    prefix: String,
    suffix: String,
}

fn is_structural_break(xot: &Xot, br_elem: Node) -> bool {
    matches!(
        get_attr(xot, br_elem, Some(WORD_NS), "type").as_deref(),
        Some("page" | "column")
    )
}

/// Collects direct `<w:t>`, `<w:tab/>`, and soft `<w:br/>` units belonging to `p_elem`
/// without descending into nested `<w:txbxContent>` or nested `<w:p>` elements.
fn collect_direct_t_units(xot: &Xot, p_elem: Node) -> Vec<DirectUnit> {
    fn walk(
        xot: &Xot,
        node: Node,
        curr_r: Option<Node>,
        curr_hl: Option<Node>,
        units: &mut Vec<DirectUnit>,
    ) {
        for child in xot.children(node) {
            let Some(el) = xot.element(child) else {
                continue;
            };
            let (local, ns) = xot.name_ns_str(el.name());
            if ns == WORD_NS && (local == "txbxContent" || local == "p") {
                continue;
            }
            let next_r = if ns == WORD_NS && local == "r" {
                Some(child)
            } else {
                curr_r
            };
            let next_hl = if ns == WORD_NS && local == "hyperlink" {
                Some(child)
            } else {
                curr_hl
            };

            if ns == WORD_NS && local == "t" {
                units.push(DirectUnit {
                    elem: child,
                    run: next_r,
                    hyperlink: next_hl,
                    text: extract_direct_text(xot, child),
                });
            } else if ns == WORD_NS && local == "tab" {
                units.push(DirectUnit {
                    elem: child,
                    run: next_r,
                    hyperlink: next_hl,
                    text: "\t".to_owned(),
                });
            } else if ns == WORD_NS && local == "br" && !is_structural_break(xot, child) {
                units.push(DirectUnit {
                    elem: child,
                    run: next_r,
                    hyperlink: next_hl,
                    text: "\n".to_owned(),
                });
            } else {
                walk(xot, child, next_r, next_hl, units);
            }
        }
    }

    let mut units = Vec::new();
    walk(xot, p_elem, None, None, &mut units);
    units
}

/// Extracts semantic visual style of a Word `<w:r>`, ignoring PDF `Type3 (N 0 R)` font noise.
fn semantic_run_style(xot: &Xot, r_elem: Option<Node>, hl_elem: Option<Node>) -> SemanticRunStyle {
    let default = SemanticRunStyle {
        hyperlink: hl_elem,
        bold: false,
        italic: false,
        underline: None,
        strike: false,
        color: None,
        highlight: None,
        sz: None,
        vert_align: None,
        font_name: None,
    };

    let Some(r_node) = r_elem else {
        return default;
    };
    let Some(rpr) = find_direct_child(xot, r_node, WORD_NS, "rPr") else {
        return default;
    };

    let bool_prop = |local: &str| -> bool {
        let Some(el) = find_direct_child(xot, rpr, WORD_NS, local) else {
            return false;
        };
        !matches!(
            get_attr(xot, el, Some(WORD_NS), "val").as_deref(),
            Some("0" | "false" | "off")
        )
    };

    let val_prop = |local: &str| -> Option<String> {
        let el = find_direct_child(xot, rpr, WORD_NS, local)?;
        get_attr(xot, el, Some(WORD_NS), "val")
    };

    let color = val_prop("color").filter(|c| c != "auto");

    let font_name = find_direct_child(xot, rpr, WORD_NS, "rFonts").and_then(|rfonts| {
        let raw = get_attr(xot, rfonts, Some(WORD_NS), "ascii")
            .or_else(|| get_attr(xot, rfonts, Some(WORD_NS), "eastAsia"))
            .or_else(|| get_attr(xot, rfonts, Some(WORD_NS), "hAnsi"));
        raw.filter(|f| !f.starts_with("Type3 ("))
    });

    SemanticRunStyle {
        hyperlink: hl_elem,
        bold: bool_prop("b"),
        italic: bool_prop("i"),
        underline: val_prop("u"),
        strike: bool_prop("strike") || bool_prop("dstrike"),
        color,
        highlight: val_prop("highlight"),
        sz: val_prop("sz"),
        vert_align: val_prop("vertAlign"),
        font_name,
    }
}

/// Collects all translatable `<w:p>` nodes from a DOCX XML part (skipping footnote/endnote separators).
fn collect_part_paragraphs(part_name: &str, xot: &Xot, doc: Node) -> Vec<Node> {
    if part_name == "word/footnotes.xml" || part_name == "word/endnotes.xml" {
        let note_tag = if part_name == "word/footnotes.xml" {
            "footnote"
        } else {
            "endnote"
        };
        let mut out = Vec::new();
        for node in xot.descendants(doc) {
            if !is_element_named(xot, node, WORD_NS, note_tag) {
                continue;
            }
            if matches!(
                get_attr(xot, node, Some(WORD_NS), "type").as_deref(),
                Some("separator" | "continuationSeparator")
            ) {
                continue;
            }
            for desc in xot.descendants(node) {
                if is_element_named(xot, desc, WORD_NS, "p") {
                    out.push(desc);
                }
            }
        }
        return out;
    }

    xot.descendants(doc)
        .filter(|&n| is_element_named(xot, n, WORD_NS, "p"))
        .collect()
}

fn prepare_paragraph(xot: &mut Xot, p_node: Node) -> Option<PreparedParagraph> {
    let units = collect_direct_t_units(xot, p_node);
    let raw_text: String = units.iter().map(|u| u.text.as_str()).collect();
    if !should_translate_text(&raw_text, false) {
        return None;
    }

    let leading_len = raw_text.len() - raw_text.trim_start().len();
    let trailing_start = raw_text.trim_end().len();
    let prefix = raw_text[..leading_len].to_owned();
    let suffix = raw_text[trailing_start..].to_owned();

    let non_empty: Vec<DirectUnit> = units.into_iter().filter(|u| !u.text.is_empty()).collect();
    if non_empty.is_empty() {
        return Some(PreparedParagraph {
            p_node,
            query: raw_text.trim().to_owned(),
            groups: None,
            prefix,
            suffix,
        });
    }

    let mut raw_groups: Vec<StyleGroup> = Vec::new();
    for u in non_empty {
        let sig = semantic_run_style(xot, u.run, u.hyperlink);
        if let Some(last) = raw_groups.last_mut()
            && last.sig == sig
        {
            last.nodes.push(u.elem);
            last.runs.push(u.run);
            last.text.push_str(&u.text);
        } else {
            let rpr_template = u
                .run
                .and_then(|r| find_direct_child(xot, r, WORD_NS, "rPr"))
                .map(|rpr| xot.clone_node(rpr));
            raw_groups.push(StyleGroup {
                sig,
                nodes: vec![u.elem],
                runs: vec![u.run],
                text: u.text,
                has_hl: u.hyperlink.is_some(),
                rpr_template,
            });
        }
    }

    // Merge whitespace-only boundary groups into adjacent content groups
    let mut groups: Vec<StyleGroup> = Vec::new();
    let mut pending_ws_nodes: Vec<Node> = Vec::new();
    let mut pending_ws_runs: Vec<Option<Node>> = Vec::new();
    let mut pending_ws_text = String::new();

    for mut g in raw_groups {
        if g.text.trim().is_empty() {
            if let Some(last) = groups.last_mut() {
                last.nodes.extend(g.nodes);
                last.runs.extend(g.runs);
                last.text.push_str(&g.text);
            } else {
                pending_ws_nodes.extend(g.nodes);
                pending_ws_runs.extend(g.runs);
                pending_ws_text.push_str(&g.text);
            }
        } else {
            if !pending_ws_text.is_empty() {
                let mut combined_nodes = std::mem::take(&mut pending_ws_nodes);
                combined_nodes.extend(g.nodes);
                g.nodes = combined_nodes;

                let mut combined_runs = std::mem::take(&mut pending_ws_runs);
                combined_runs.extend(g.runs);
                g.runs = combined_runs;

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
        last.nodes.extend(pending_ws_nodes);
        last.runs.extend(pending_ws_runs);
        last.text.push_str(&pending_ws_text);
    }

    if groups.len() < 2 || contains_literal_inline_tags(&raw_text) {
        return Some(PreparedParagraph {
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

    Some(PreparedParagraph {
        p_node,
        query: tagged_query,
        groups: Some(groups),
        prefix,
        suffix,
    })
}

fn clear_direct_units(
    xot: &mut Xot,
    units: &[DirectUnit],
    keep_nodes: &HashSet<Node>,
) -> std::result::Result<(), xot::Error> {
    for u in units {
        if keep_nodes.contains(&u.elem) {
            continue;
        }
        if is_element_named(xot, u.elem, WORD_NS, "t") {
            set_element_text(xot, u.elem, "", true)?;
        } else if is_element_named(xot, u.elem, WORD_NS, "tab")
            || is_element_named(xot, u.elem, WORD_NS, "br")
        {
            xot.remove(u.elem)?;
        }
    }
    Ok(())
}

/// Writes `value` into `target_el`, emitting genuine `<w:tab/>` and `<w:br/>` elements for `\t` and `\n`.
fn write_value_into_slot(
    xot: &mut Xot,
    mut target_el: Option<Node>,
    r_elem: Option<Node>,
    value: &str,
) -> std::result::Result<(), xot::Error> {
    let clean = value.replace("\r\n", "\n");
    let w_ns = xot.add_namespace(WORD_NS);
    let t_name = xot.add_name_ns("t", w_ns);
    let br_name = xot.add_name_ns("br", w_ns);
    let tab_name = xot.add_name_ns("tab", w_ns);

    match target_el {
        Some(el) if !is_element_named(xot, el, WORD_NS, "t") => {
            let replacement = xot.new_element(t_name);
            if xot.parent(el).is_some() {
                xot.insert_before(el, replacement)?;
                xot.remove(el)?;
                target_el = Some(replacement);
            } else if let Some(run) = r_elem {
                xot.append(run, replacement)?;
                target_el = Some(replacement);
            } else {
                return Ok(());
            }
        }
        None => {
            if let Some(run) = r_elem {
                let replacement = xot.new_element(t_name);
                xot.append(run, replacement)?;
                target_el = Some(replacement);
            } else {
                return Ok(());
            }
        }
        Some(_) => {}
    }

    let Some(t_el) = target_el else {
        return Ok(());
    };

    if !clean.contains('\n') && !clean.contains('\t') {
        set_element_text(xot, t_el, &clean, true)?;
        return Ok(());
    }

    if xot.parent(t_el).is_none() {
        set_element_text(xot, t_el, &clean, true)?;
        return Ok(());
    }

    // Split on '\n' and '\t' preserving delimiters
    let mut tokens: Vec<&str> = Vec::new();
    let mut last = 0usize;
    for (idx, ch) in clean.char_indices() {
        if ch == '\n' || ch == '\t' {
            if idx > last {
                tokens.push(&clean[last..idx]);
            }
            tokens.push(&clean[idx..idx + 1]);
            last = idx + 1;
        }
    }
    if last < clean.len() {
        tokens.push(&clean[last..]);
    }

    if tokens.is_empty() {
        set_element_text(xot, t_el, "", true)?;
        return Ok(());
    }

    for tok in tokens {
        let node = match tok {
            "\n" => xot.new_element(br_name),
            "\t" => xot.new_element(tab_name),
            text => {
                let n = xot.new_element(t_name);
                set_element_text(xot, n, text, true)?;
                n
            }
        };
        xot.insert_before(t_el, node)?;
    }
    xot.remove(t_el)?;
    Ok(())
}

fn apply_paragraph_translation(
    xot: &mut Xot,
    prepared: &PreparedParagraph,
    translated_raw: &str,
) -> std::result::Result<(), xot::Error> {
    let all_units = collect_direct_t_units(xot, prepared.p_node);
    let mut translated = translated_raw.to_owned();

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

            // Case 1: Standard order [0, 1, ..., N-1]
            if order == standard_order {
                let mut keep_nodes: HashSet<Node> = HashSet::new();
                let mut slot_targets: Vec<(Node, Option<Node>, &str)> = Vec::new();
                for (idx, seg_text) in &segments {
                    let g = &groups[*idx];
                    let t_target = g
                        .nodes
                        .iter()
                        .copied()
                        .find(|&n| is_element_named(xot, n, WORD_NS, "t"))
                        .unwrap_or(g.nodes[0]);
                    keep_nodes.insert(t_target);
                    slot_targets.push((t_target, g.runs[0], seg_text.as_str()));
                }
                clear_direct_units(xot, &all_units, &keep_nodes)?;
                for (t_target, slot_r, seg_text) in slot_targets {
                    write_value_into_slot(xot, Some(t_target), slot_r, seg_text)?;
                }
                return Ok(());
            }

            // Case 2: Reordered target-language grammar without hyperlinks -> swap run rPr templates
            let has_hyperlinks = groups.iter().any(|g| g.has_hl);
            let unique_order: HashSet<usize> = order.iter().copied().collect();
            if !has_hyperlinks
                && segments.len() == groups.len()
                && unique_order.len() == groups.len()
            {
                let mut keep_nodes: HashSet<Node> = HashSet::new();
                let mut slot_targets: Vec<(Node, Option<Node>, &str)> = Vec::new();
                for (pos, (src_idx, seg_text)) in segments.iter().enumerate() {
                    let slot_g = &groups[pos];
                    let t_target = slot_g
                        .nodes
                        .iter()
                        .copied()
                        .find(|&n| is_element_named(xot, n, WORD_NS, "t"))
                        .unwrap_or(slot_g.nodes[0]);
                    let slot_run = slot_g.runs[0];
                    keep_nodes.insert(t_target);
                    if let Some(run_node) = slot_run {
                        if let Some(old_rpr) = find_direct_child(xot, run_node, WORD_NS, "rPr") {
                            xot.remove(old_rpr)?;
                        }
                        if let Some(tpl_rpr) = groups[*src_idx].rpr_template {
                            let cloned = xot.clone_node(tpl_rpr);
                            xot.prepend(run_node, cloned)?;
                        }
                    }
                    slot_targets.push((t_target, slot_run, seg_text.as_str()));
                }
                clear_direct_units(xot, &all_units, &keep_nodes)?;
                for (t_target, slot_run, seg_text) in slot_targets {
                    write_value_into_slot(xot, Some(t_target), slot_run, seg_text)?;
                }
                return Ok(());
            }

            // Case 3: Safe fallback around hyperlinks or irregular splits
            let plain: String = segments.iter().map(|(_, s)| s.as_str()).collect();
            let t_elems: Vec<&DirectUnit> = all_units
                .iter()
                .filter(|u| is_element_named(xot, u.elem, WORD_NS, "t"))
                .collect();
            if let Some(target_u) = t_elems
                .iter()
                .find(|u| !u.text.trim().is_empty())
                .or_else(|| t_elems.first())
            {
                let keep: HashSet<Node> = [target_u.elem].into_iter().collect();
                clear_direct_units(xot, &all_units, &keep)?;
                write_value_into_slot(xot, Some(target_u.elem), target_u.run, &plain)?;
                return Ok(());
            }
        }

        translated = strip_inline_tags(&translated);
    }

    let final_text = format!("{}{translated}{}", prepared.prefix, prepared.suffix);
    let t_elems: Vec<&DirectUnit> = all_units
        .iter()
        .filter(|u| is_element_named(xot, u.elem, WORD_NS, "t"))
        .collect();
    if let Some(target_u) = t_elems
        .iter()
        .find(|u| !u.text.trim().is_empty())
        .or_else(|| t_elems.first())
    {
        let keep: HashSet<Node> = [target_u.elem].into_iter().collect();
        clear_direct_units(xot, &all_units, &keep)?;
        write_value_into_slot(xot, Some(target_u.elem), target_u.run, &final_text)?;
    } else if let Some(first_run) = find_direct_child(xot, prepared.p_node, WORD_NS, "r") {
        let empty_keep = HashSet::new();
        clear_direct_units(xot, &all_units, &empty_keep)?;
        write_value_into_slot(xot, None, Some(first_run), &final_text)?;
    } else {
        let w_ns = xot.add_namespace(WORD_NS);
        let r_name = xot.add_name_ns("r", w_ns);
        let run = xot.new_element(r_name);
        xot.append(prepared.p_node, run)?;
        write_value_into_slot(xot, None, Some(run), &final_text)?;
    }

    Ok(())
}

/// Translates Microsoft Word (`.docx`) documents via lossless OOXML ZIP+XML patching.
#[derive(Debug, Default, Clone, Copy)]
pub struct DocxTranslator;

impl DocxTranslator {
    /// Inspects a `.docx` file to report paragraph, table, word, character, and unique segment counts.
    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("docx", "File not found");
        }
        let parts = match read_matching_entries(file_path, is_docx_text_part) {
            Ok(p) => p,
            Err(e) => return InspectInfo::error("docx", e.to_string()),
        };

        let mut body_paragraphs = 0usize;
        let mut body_tables = 0usize;
        let mut total_words = 0usize;
        let mut total_chars = 0usize;
        let mut unique_texts: HashSet<String> = HashSet::new();

        for (part_name, bytes) in parts {
            let (xot, doc) = match parse_xml(&bytes, &part_name) {
                Ok(parsed) => parsed,
                Err(e) => return InspectInfo::error("docx", e.to_string()),
            };

            if part_name == "word/document.xml"
                && let Some(root) = xot.document_element(doc).ok()
                && let Some(body) = find_direct_child(&xot, root, WORD_NS, "body")
            {
                for child in xot.children(body) {
                    if is_element_named(&xot, child, WORD_NS, "p") {
                        body_paragraphs += 1;
                    } else if is_element_named(&xot, child, WORD_NS, "tbl") {
                        body_tables += 1;
                    }
                }
            }

            for p_node in collect_part_paragraphs(&part_name, &xot, doc) {
                let units = collect_direct_t_units(&xot, p_node);
                let text: String = units.into_iter().map(|u| u.text).collect();
                if !text.is_empty() {
                    total_words += count_words_multilingual(&text);
                    if should_translate_text(&text, false) {
                        let trimmed = text.trim();
                        total_chars += trimmed.chars().count();
                        unique_texts.insert(trimmed.to_owned());
                    }
                }
            }
        }

        let unique_char_count: usize = unique_texts.iter().map(|t| t.chars().count()).sum();
        let mut info = InspectInfo::new("docx");
        info.paragraphs = Some(body_paragraphs);
        info.tables = Some(body_tables);
        info.word_count = Some(total_words);
        info.char_count = Some(total_chars);
        info.unique_char_count = Some(unique_char_count);
        info.translatable_segments = Some(unique_texts.len());
        info
    }
}

impl DocumentTranslator for DocxTranslator {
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
                &ctx.t("progress_reading_docx"),
            );

            let raw_parts = read_matching_entries(&req.file_path, is_docx_text_part)
                .map_err(|e| RakuTransError::InvalidInput(format!("Failed to read DOCX: {e}")))?;

            // Phase 1: collect unique translation queries deterministically
            let mut seen = HashSet::new();
            let mut unique_texts = Vec::new();
            for (part_name, bytes) in &raw_parts {
                let (mut xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                let paragraphs = collect_part_paragraphs(part_name, &xot, doc);
                for p_node in paragraphs {
                    if let Some(prep) = prepare_paragraph(&mut xot, p_node)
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
                    Some(".docx"),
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
                    &ctx.t("progress_no_translatable_doc"),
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
                &ctx.t("progress_applying_docx"),
            );

            // Phase 3: patch modified XML parts losslessly
            let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
            for (part_name, bytes) in &raw_parts {
                let (mut xot, doc) = parse_xml(bytes, part_name)
                    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
                let paragraphs = collect_part_paragraphs(part_name, &xot, doc);
                let mut part_modified = false;

                for p_node in paragraphs {
                    if let Some(prep) = prepare_paragraph(&mut xot, p_node)
                        && let Some(translated) = translation_map.get(&prep.query)
                    {
                        apply_paragraph_translation(&mut xot, &prep, translated)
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
                &ctx.t("progress_saving_docx"),
            );

            let out_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                Some(".docx"),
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

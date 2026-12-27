use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use hayro_syntax::object::dict::keys;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Resources;
use hayro_syntax::xref::XRef;

use super::fonts::{decode_pdf_text_string, expand_ligatures};
use super::MAX_FORM_XOBJECT_DEPTH;

const MAX_DEST_HOPS: usize = 8;
const MAX_NAME_TREE_NODES: usize = 8192;
const MAX_OUTLINE_WALK_NODES: usize = 1024;
const MAX_NAME_TREE_DEPTH: usize = 16;
const MAX_ANNOT_WALK_NODES: usize = 2048;
const MAX_ACROFORM_WALK_NODES: usize = 2048;
const MAX_FIELD_TREE_DEPTH: usize = 16;
const MAX_ANNOT_STRING_BYTES: usize = 16 * 1024;
const MAX_MULTI_SELECT_VALUES: usize = 64;

#[derive(Debug, Clone)]
pub(in crate::extract) struct OutlineNode {
    pub(in crate::extract) title: String,
    pub(in crate::extract) page_index: Option<usize>,
    pub(in crate::extract) children: Vec<OutlineNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::extract) struct PdfAnnotationEntry {
    pub(in crate::extract) author: Option<String>,
    pub(in crate::extract) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::extract) struct PdfFormFieldEntry {
    pub(in crate::extract) name: String,
    pub(in crate::extract) value: String,
}

#[derive(Debug, Clone, Default)]
pub(in crate::extract) struct PageExtras {
    pub(in crate::extract) annotations: Vec<PdfAnnotationEntry>,
    pub(in crate::extract) form_fields: Vec<PdfFormFieldEntry>,
}

#[derive(Debug, Clone, Default)]
pub(in crate::extract) struct DocumentExtras {
    pub(in crate::extract) per_page: HashMap<usize, PageExtras>,
    pub(in crate::extract) orphan_form_fields: Vec<PdfFormFieldEntry>,
    pub(in crate::extract) has_unresolved_annotations: bool,
}

impl super::ReadOnlyPdf {
    pub(in crate::extract) fn extract_outline(
        &self,
        max_depth: usize,
        max_items: usize,
    ) -> Option<Vec<OutlineNode>> {
        let xref = self.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        let outlines = catalog.get::<Dict<'_>>(b"Outlines")?;
        let first_ref = outlines.get_ref(b"First")?;

        let page_index_by_id = self.page_index_map();
        let named_dests = collect_named_destinations(&catalog);

        let mut ctx = OutlineWalk {
            xref,
            max_depth,
            max_items,
            page_index_by_id,
            named_dests: &named_dests,
            visited: HashSet::new(),
            budget: MAX_OUTLINE_WALK_NODES,
        };
        let items = walk_outline_chain(&mut ctx, first_ref.into(), 0);
        (!items.is_empty()).then_some(items)
    }

    pub(in crate::extract) fn extract_document_extras(
        &self,
        pages_to_inspect: usize,
    ) -> DocumentExtras {
        let xref = self.pdf.xref();
        let page_index_by_id = self.page_index_map();
        let mut extras = DocumentExtras::default();

        let mut seen_widget_ids: HashSet<ObjectIdentifier> = HashSet::new();
        let mut emitted_fields: HashSet<(Option<usize>, Rc<str>, Rc<str>)> = HashSet::new();
        let mut emitted_name_values: HashSet<(Rc<str>, Rc<str>)> = HashSet::new();
        let mut annot_budget = MAX_ANNOT_WALK_NODES;

        for (page_idx, page) in self.pdf.pages().iter().take(pages_to_inspect).enumerate() {
            if !page.raw().contains_key(b"Annots") {
                continue;
            }
            let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
                extras.has_unresolved_annotations = true;
                continue;
            };
            let mut visited_page_annots: HashSet<ObjectIdentifier> = HashSet::new();
            for item in annots.raw_iter() {
                if annot_budget == 0 {
                    extras.has_unresolved_annotations = true;
                    break;
                }
                annot_budget -= 1;

                let (dict_opt, obj_id) = match item {
                    hayro_syntax::object::MaybeRef::Ref(r) => {
                        let id = ObjectIdentifier::from(r);
                        if !visited_page_annots.insert(id) {
                            extras.has_unresolved_annotations = true;
                            continue;
                        }
                        (xref.get::<Dict<'_>>(id), Some(id))
                    }
                    hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => {
                        let id = d.obj_id();
                        (Some(d), id)
                    }
                    _ => continue,
                };
                let Some(dict) = dict_opt else {
                    extras.has_unresolved_annotations = true;
                    continue;
                };
                let subtype = read_pdf_name(&dict, b"Subtype").unwrap_or_default();
                if matches!(subtype.as_str(), "Link" | "Popup") {
                    continue;
                }
                // ISO 32000-1 Table 165: bit 2 (mask 2) = Hidden, bit 6 (mask 32) = NoView.
                let annot_flags = dict
                    .get::<f32>(b"F")
                    .filter(|v| v.is_finite())
                    .map(|v| v.trunc() as i64)
                    .unwrap_or(0);
                if (annot_flags & (2 | 32)) != 0 {
                    if subtype == "Widget" {
                        if let Some(id) = obj_id {
                            seen_widget_ids.insert(id);
                        }
                    }
                    extras.has_unresolved_annotations = true;
                    continue;
                }
                if subtype == "Widget" {
                    if let Some(id) = obj_id {
                        seen_widget_ids.insert(id);
                    }
                    let (field_opt, unresolved, parent_val_id) =
                        extract_form_field(xref, &dict, obj_id, true);
                    if let Some(pid) = parent_val_id {
                        seen_widget_ids.insert(pid);
                    }
                    if unresolved {
                        extras.has_unresolved_annotations = true;
                    }
                    if let Some(field) = field_opt {
                        let name_rc: Rc<str> = Rc::from(field.name.as_str());
                        let val_rc: Rc<str> = Rc::from(field.value.as_str());
                        if emitted_fields.insert((
                            Some(page_idx),
                            Rc::clone(&name_rc),
                            Rc::clone(&val_rc),
                        )) {
                            emitted_name_values.insert((name_rc, val_rc));
                            extras
                                .per_page
                                .entry(page_idx)
                                .or_default()
                                .form_fields
                                .push(field);
                        }
                    } else if dict.contains_key(b"AP") {
                        extras.has_unresolved_annotations = true;
                    }
                    continue;
                }

                let (text, text_clipped) = read_pdf_text(&dict, b"Contents");
                let (author, author_clipped) = read_pdf_text(&dict, b"T");
                if text_clipped || author_clipped {
                    extras.has_unresolved_annotations = true;
                }
                let is_text_markup = matches!(
                    subtype.as_str(),
                    "Text"
                        | "FreeText"
                        | "Highlight"
                        | "Underline"
                        | "Squiggly"
                        | "StrikeOut"
                        | "Caret"
                        | "Note"
                );
                if let Some(text) = text {
                    extras
                        .per_page
                        .entry(page_idx)
                        .or_default()
                        .annotations
                        .push(PdfAnnotationEntry { author, text });
                    if !is_text_markup {
                        extras.has_unresolved_annotations = true;
                    }
                } else if !is_text_markup || dict.contains_key(b"AP") {
                    extras.has_unresolved_annotations = true;
                }
            }
        }

        // Second pass: walk catalog /AcroForm /Fields for fields not already emitted via /Annots.
        if let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) {
            if let Some(acro_form) = catalog.get::<Dict<'_>>(b"AcroForm") {
                if let Some(fields) = acro_form.get::<Array<'_>>(b"Fields") {
                    let mut ctx = AcroFormWalk {
                        xref,
                        pages_to_inspect,
                        page_index_by_id,
                        seen_widget_ids: &seen_widget_ids,
                        emitted_fields: &mut emitted_fields,
                        emitted_name_values: &mut emitted_name_values,
                        visited: HashSet::new(),
                        ancestors: HashSet::new(),
                        budget: MAX_ACROFORM_WALK_NODES,
                        extras: &mut extras,
                    };
                    walk_acroform_fields(&mut ctx, &fields, 0);
                } else if acro_form.contains_key(b"Fields") || acro_form.contains_key(b"XFA") {
                    extras.has_unresolved_annotations = true;
                }
                if acro_form.contains_key(b"XFA") {
                    extras.has_unresolved_annotations = true;
                }
            }
        }

        extras
    }
}

fn read_pdf_name(dict: &Dict<'_>, key: &[u8]) -> Option<String> {
    let name = dict.get::<Name<'_>>(key)?;
    let trimmed = name.as_str().trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_pdf_text(dict: &Dict<'_>, key: &[u8]) -> (Option<String>, bool) {
    let Some(raw) = dict.get::<hayro_syntax::object::String<'_>>(key) else {
        return (None, false);
    };
    decode_bounded_pdf_text(raw.as_ref())
}

fn decode_bounded_pdf_text(bytes: &[u8]) -> (Option<String>, bool) {
    let clipped = bytes.len() > MAX_ANNOT_STRING_BYTES;
    let slice = if clipped {
        &bytes[..MAX_ANNOT_STRING_BYTES]
    } else {
        bytes
    };
    let decoded = expand_ligatures(decode_pdf_text_string(slice));
    let normalized = decoded.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    ((!trimmed.is_empty()).then(|| trimmed.to_string()), clipped)
}

fn collect_parent_chain<'a>(
    xref: &'a XRef,
    dict: &Dict<'a>,
    start_id: Option<ObjectIdentifier>,
) -> (Vec<(ObjectIdentifier, Dict<'a>)>, bool) {
    let mut chain = Vec::new();
    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    if let Some(id) = start_id {
        visited.insert(id);
    }
    let mut cur_parent = dict.get_ref(b"Parent").map(ObjectIdentifier::from);
    let mut hit_guard = false;
    while let Some(pid) = cur_parent {
        if chain.len() >= MAX_FIELD_TREE_DEPTH || !visited.insert(pid) {
            hit_guard = true;
            break;
        }
        let Some(parent_dict) = xref.get::<Dict<'_>>(pid) else {
            break;
        };
        cur_parent = parent_dict.get_ref(b"Parent").map(ObjectIdentifier::from);
        chain.push((pid, parent_dict));
    }
    (chain, hit_guard)
}

fn resolve_field_name(dict: &Dict<'_>, parents: &[(ObjectIdentifier, Dict<'_>)]) -> (String, bool) {
    let mut parts: Vec<String> = Vec::new();
    let mut clipped = false;
    let (t, t_clipped) = read_pdf_text(dict, b"T");
    clipped |= t_clipped;
    if let Some(t) = t {
        parts.push(t);
    }
    for (_, parent_dict) in parents {
        let (t, p_clipped) = read_pdf_text(parent_dict, b"T");
        clipped |= p_clipped;
        if let Some(t) = t {
            parts.push(t);
        }
    }
    if parts.is_empty() {
        let (tu, tu_clipped) = read_pdf_text(dict, b"TU");
        return (tu.unwrap_or_default(), clipped || tu_clipped);
    }
    parts.reverse();
    (parts.join("."), clipped)
}

fn resolve_field_type(dict: &Dict<'_>, parents: &[(ObjectIdentifier, Dict<'_>)]) -> Option<String> {
    if let Some(ft) = read_pdf_name(dict, b"FT") {
        return Some(ft);
    }
    for (_, parent_dict) in parents {
        if let Some(ft) = read_pdf_name(parent_dict, b"FT") {
            return Some(ft);
        }
    }
    None
}

fn decode_value_object(obj: Object<'_>) -> (Option<String>, bool) {
    match obj {
        Object::String(s) => decode_bounded_pdf_text(s.as_ref()),
        Object::Name(n) => {
            let s = n.as_str().trim();
            ((!s.is_empty()).then(|| s.to_string()), false)
        }
        Object::Array(arr) => {
            let mut vals = Vec::new();
            let mut capped = false;
            for item in arr.iter::<Object<'_>>() {
                if vals.len() >= MAX_MULTI_SELECT_VALUES {
                    capped = true;
                    break;
                }
                match item {
                    Object::String(s) => {
                        let (decoded, str_clipped) = decode_bounded_pdf_text(s.as_ref());
                        capped |= str_clipped;
                        if let Some(decoded) = decoded {
                            vals.push(decoded);
                        }
                    }
                    Object::Name(n) => {
                        let s = n.as_str().trim();
                        if !s.is_empty() {
                            vals.push(s.to_string());
                        }
                    }
                    _ => {}
                }
            }
            ((!vals.is_empty()).then(|| vals.join(", ")), capped)
        }
        Object::Dict(_) | Object::Stream(_) => (None, true),
        _ => (None, false),
    }
}

fn extract_form_field(
    xref: &XRef,
    dict: &Dict<'_>,
    obj_id: Option<ObjectIdentifier>,
    allow_as_fallback: bool,
) -> (Option<PdfFormFieldEntry>, bool, Option<ObjectIdentifier>) {
    let (parents, hit_guard) = collect_parent_chain(xref, dict, obj_id);
    let ft = resolve_field_type(dict, &parents);
    if ft.as_deref() == Some("Sig") {
        return (None, true, None);
    }
    let (name, name_clipped) = resolve_field_name(dict, &parents);
    let mut unresolved = hit_guard || name_clipped;
    let mut parent_val_id = None;

    // Look for /V on dict first, then walk the pre-collected /Parent chain.
    let mut value: Option<String> = None;
    if let Some(v_obj) = dict.get::<Object<'_>>(b"V") {
        let (decoded, unres) = decode_value_object(v_obj);
        unresolved |= unres;
        value = decoded;
    } else {
        for (pid, parent_dict) in &parents {
            if let Some(v_obj) = parent_dict.get::<Object<'_>>(b"V") {
                let (decoded, unres) = decode_value_object(v_obj);
                unresolved |= unres;
                if decoded.is_some() {
                    parent_val_id = Some(*pid);
                    value = decoded;
                }
                break;
            }
        }
    }

    // Fall back to widget appearance state /AS (e.g. checkbox /Yes) when /V is absent.
    if value.is_none() && allow_as_fallback {
        if let Some(state) = read_pdf_name(dict, b"AS") {
            if !state.eq_ignore_ascii_case("Off") {
                value = Some(state);
            }
        }
    }

    let entry = value.map(|value| PdfFormFieldEntry { name, value });
    (entry, unresolved, parent_val_id)
}

struct AcroFormWalk<'a> {
    xref: &'a XRef,
    pages_to_inspect: usize,
    page_index_by_id: &'a HashMap<ObjectIdentifier, usize>,
    seen_widget_ids: &'a HashSet<ObjectIdentifier>,
    emitted_fields: &'a mut HashSet<(Option<usize>, Rc<str>, Rc<str>)>,
    emitted_name_values: &'a mut HashSet<(Rc<str>, Rc<str>)>,
    visited: HashSet<ObjectIdentifier>,
    ancestors: HashSet<ObjectIdentifier>,
    budget: usize,
    extras: &'a mut DocumentExtras,
}

fn walk_acroform_fields(ctx: &mut AcroFormWalk<'_>, fields: &Array<'_>, depth: usize) {
    if depth >= MAX_FIELD_TREE_DEPTH {
        ctx.extras.has_unresolved_annotations = true;
        return;
    }
    for item in fields.raw_iter() {
        if ctx.budget == 0 {
            ctx.extras.has_unresolved_annotations = true;
            return;
        }
        ctx.budget -= 1;

        let (dict_opt, obj_id) = match item {
            hayro_syntax::object::MaybeRef::Ref(r) => {
                let id = ObjectIdentifier::from(r);
                if ctx.ancestors.contains(&id) {
                    ctx.extras.has_unresolved_annotations = true;
                    continue;
                }
                if !ctx.visited.insert(id) {
                    continue;
                }
                (ctx.xref.get::<Dict<'_>>(id), Some(id))
            }
            hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => {
                let id = d.obj_id();
                (Some(d), id)
            }
            _ => continue,
        };
        let Some(dict) = dict_opt else {
            ctx.extras.has_unresolved_annotations = true;
            continue;
        };

        let kids = dict.get::<Array<'_>>(b"Kids");
        let already_emitted_as_widget = obj_id.is_some_and(|id| ctx.seen_widget_ids.contains(&id));

        if let Some(ref kids_arr) = kids {
            if let Some(id) = obj_id {
                ctx.ancestors.insert(id);
            }
            walk_acroform_fields(ctx, kids_arr, depth + 1);
            if let Some(id) = obj_id {
                ctx.ancestors.remove(&id);
            }
        }

        if already_emitted_as_widget {
            continue;
        }

        // Emit fields with a value (terminal fields, or parent fields whose /Kids had no page widgets).
        if kids.is_none() || dict.contains_key(b"V") {
            let (field_opt, unresolved, _) =
                extract_form_field(ctx.xref, &dict, obj_id, kids.is_none());
            if unresolved {
                ctx.extras.has_unresolved_annotations = true;
            }
            if let Some(field) = field_opt {
                let page_idx = dict
                    .get_ref(b"P")
                    .map(ObjectIdentifier::from)
                    .and_then(|pid| ctx.page_index_by_id.get(&pid).copied())
                    .filter(|&idx| idx < ctx.pages_to_inspect);
                let name_rc: Rc<str> = Rc::from(field.name.as_str());
                let val_rc: Rc<str> = Rc::from(field.value.as_str());
                let nv_key = (Rc::clone(&name_rc), Rc::clone(&val_rc));
                let already_on_any_page =
                    page_idx.is_none() && ctx.emitted_name_values.contains(&nv_key);
                if !already_on_any_page && ctx.emitted_fields.insert((page_idx, name_rc, val_rc)) {
                    ctx.emitted_name_values.insert(nv_key);
                    if let Some(idx) = page_idx {
                        ctx.extras
                            .per_page
                            .entry(idx)
                            .or_default()
                            .form_fields
                            .push(field);
                    } else {
                        ctx.extras.orphan_form_fields.push(field);
                    }
                }
            }
        }
    }
}

pub(super) fn resources_contain_image_xobject(
    resources: &Resources<'_>,
    visited_forms: &mut HashSet<ObjectIdentifier>,
    depth: usize,
) -> bool {
    let mut cur = Some(resources);
    while let Some(res) = cur {
        if scan_resource_scope_for_image(res, visited_forms, depth) {
            return true;
        }
        cur = res.parent();
    }
    false
}

fn scan_resource_scope_for_image(
    resources: &Resources<'_>,
    visited_forms: &mut HashSet<ObjectIdentifier>,
    depth: usize,
) -> bool {
    if depth > MAX_FORM_XOBJECT_DEPTH {
        return false;
    }
    for name in resources.x_objects.keys() {
        if let Some(stream) = resources.x_objects.get::<Stream<'_>>(name.as_ref()) {
            if let Some(subtype) = stream.dict().get::<Name<'_>>(keys::SUBTYPE) {
                if subtype.as_str() == "Image" {
                    return true;
                }
                if subtype.as_str() == "Form" {
                    if let Some(id) = stream.dict().obj_id() {
                        if !visited_forms.insert(id) {
                            continue;
                        }
                    }
                    if let Some(child_res_dict) = stream.dict().get::<Dict<'_>>(keys::RESOURCES) {
                        let child_res = Resources::from_parent(child_res_dict, resources.clone());
                        // Inspect only the form's local /Resources dict; never re-walk parents.
                        if scan_resource_scope_for_image(&child_res, visited_forms, depth + 1) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

struct OutlineWalk<'a> {
    xref: &'a XRef,
    max_depth: usize,
    max_items: usize,
    page_index_by_id: &'a HashMap<ObjectIdentifier, usize>,
    named_dests: &'a HashMap<Vec<u8>, ObjectIdentifier>,
    visited: HashSet<ObjectIdentifier>,
    budget: usize,
}

fn walk_outline_chain(
    ctx: &mut OutlineWalk<'_>,
    mut current_id: ObjectIdentifier,
    depth: usize,
) -> Vec<OutlineNode> {
    let mut out = Vec::new();
    if depth >= ctx.max_depth {
        return out;
    }

    while ctx.budget > 0 && out.len() < ctx.max_items {
        ctx.budget -= 1;
        if !ctx.visited.insert(current_id) {
            break;
        }
        let Some(dict) = ctx.xref.get::<Dict<'_>>(current_id) else {
            break;
        };
        let title = dict
            .get::<hayro_syntax::object::String<'_>>(b"Title")
            .map(|s| decode_pdf_text_string(&s))
            .unwrap_or_default();
        let page_index = resolve_outline_page_index(&dict, ctx.page_index_by_id, ctx.named_dests);

        let children = if depth + 1 < ctx.max_depth {
            if let Some(first_child) = dict.get_ref(b"First") {
                walk_outline_chain(ctx, first_child.into(), depth + 1)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        out.push(OutlineNode {
            title,
            page_index,
            children,
        });

        let Some(next_ref) = dict.get_ref(b"Next") else {
            break;
        };
        current_id = next_ref.into();
    }

    out
}

fn resolve_outline_page_index(
    dict: &Dict<'_>,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<Vec<u8>, ObjectIdentifier>,
) -> Option<usize> {
    if let Some(obj) = dict.get::<Object<'_>>(b"Dest") {
        if let Some(idx) = resolve_dest_object(obj, page_index_by_id, named_dests) {
            return Some(idx);
        }
    }
    if let Some(action) = dict.get::<Dict<'_>>(b"A") {
        let is_goto = action
            .get::<Name<'_>>(b"S")
            .is_some_and(|n| n.as_str() == "GoTo");
        if is_goto {
            if let Some(d_obj) = action.get::<Object<'_>>(b"D") {
                return resolve_dest_object(d_obj, page_index_by_id, named_dests);
            }
        }
    }
    None
}

pub(super) fn resolve_dest_object(
    mut obj: Object<'_>,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<Vec<u8>, ObjectIdentifier>,
) -> Option<usize> {
    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    for _ in 0..MAX_DEST_HOPS {
        match obj {
            Object::Array(arr) => {
                if let Some(page_id) = first_array_page_ref(&arr) {
                    if let Some(&idx) = page_index_by_id.get(&page_id) {
                        return Some(idx);
                    }
                }
                if let Some(page_num) = arr.iter::<i32>().next() {
                    if page_num >= 0 {
                        return Some(page_num as usize);
                    }
                }
                return None;
            }
            Object::Name(name) => {
                return named_dests
                    .get(name.as_ref())
                    .and_then(|id| page_index_by_id.get(id).copied());
            }
            Object::String(s) => {
                return named_dests
                    .get(s.as_ref())
                    .and_then(|id| page_index_by_id.get(id).copied());
            }
            Object::Dict(d) => {
                if let Some(id) = d.obj_id() {
                    if !visited.insert(id) {
                        return None;
                    }
                }
                let inner = d.get::<Object<'_>>(b"D")?;
                obj = inner;
            }
            _ => return None,
        }
    }
    None
}

fn first_array_page_ref(arr: &Array<'_>) -> Option<ObjectIdentifier> {
    if let Some(obj_ref) = arr.raw_iter().next().and_then(|item| match item {
        hayro_syntax::object::MaybeRef::Ref(r) => Some(ObjectIdentifier::from(r)),
        hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => d.obj_id(),
        _ => None,
    }) {
        return Some(obj_ref);
    }
    None
}

fn collect_named_destinations(catalog: &Dict<'_>) -> HashMap<Vec<u8>, ObjectIdentifier> {
    let mut map = HashMap::new();
    // PDF 1.1 /Dests dictionary on Catalog.
    if let Some(dests_dict) = catalog.get::<Dict<'_>>(b"Dests") {
        for key in dests_dict.keys() {
            if let Some(page_id) = extract_dest_page_id(dests_dict.get::<Object<'_>>(key.as_ref()))
            {
                map.insert(key.as_ref().to_vec(), page_id);
            }
        }
    }
    // PDF 1.2+ /Names -> /Dests name tree.
    if let Some(names) = catalog.get::<Dict<'_>>(b"Names") {
        if let Some(dests_tree) = names.get::<Dict<'_>>(b"Dests") {
            let mut budget = MAX_NAME_TREE_NODES;
            walk_dest_name_tree(&dests_tree, &mut map, 0, &mut budget);
        }
    }
    map
}

pub(super) fn walk_dest_name_tree(
    node: &Dict<'_>,
    out: &mut HashMap<Vec<u8>, ObjectIdentifier>,
    depth: usize,
    budget: &mut usize,
) {
    if depth >= MAX_NAME_TREE_DEPTH || out.len() >= 4096 || *budget == 0 {
        return;
    }
    *budget -= 1;
    if let Some(names_arr) = node.get::<Array<'_>>(b"Names") {
        let mut iter = names_arr.iter::<Object<'_>>();
        while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
            if out.len() >= 4096 || *budget == 0 {
                return;
            }
            *budget -= 1;
            if let Object::String(key_str) = k {
                if let Some(page_id) = extract_dest_page_id(Some(v)) {
                    out.insert(key_str.as_ref().to_vec(), page_id);
                }
            }
        }
    }
    if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        for kid in kids.iter::<Dict<'_>>() {
            if out.len() >= 4096 || *budget == 0 {
                return;
            }
            walk_dest_name_tree(&kid, out, depth + 1, budget);
        }
    }
}

fn extract_dest_page_id(obj: Option<Object<'_>>) -> Option<ObjectIdentifier> {
    match obj? {
        Object::Array(arr) => first_array_page_ref(&arr),
        Object::Dict(d) => d
            .get::<Array<'_>>(b"D")
            .and_then(|arr| first_array_page_ref(&arr)),
        _ => None,
    }
}

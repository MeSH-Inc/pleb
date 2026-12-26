use std::collections::{HashMap, HashSet};

use super::html_tree::{Element, Html, Node, NodeId, NodeRef};
use serde::{Deserialize, Serialize};

use super::dom::{
    classify_element_visibility, doc_has_content_landmark,
    extract_bounded_visible_text_with_stylesheet, has_boilerplate_pattern_attr, has_class_token,
    has_h1_descendant, is_closed_block, is_heading_tag, is_inert_tag, is_landmark_element,
    parse_html_dimension, select_root_id, should_emit_rescued_heading, ElementVisibility,
    NodeMetrics, PanelStyle, RescuedPanelKind, RescuedPanelMeta, StaticStylesheet,
};
use super::{floor_char_boundary, ExtractionScope, OutputFormat, RevealPolicy};

pub const MAX_UI_GATES: usize = 16;
pub const MAX_UI_GATE_LABELS: usize = 16;
pub const MAX_EXPANDED_PANELS: usize = 32;
pub(crate) const MAX_UI_GATE_LABEL_BYTES: usize = 64;
pub(crate) const MAX_UI_GATE_HEADING_BYTES: usize = 120;

const MAX_CUE_LABELS: usize = 6;
const MAX_CUE_BYTES: usize = 220;

/// Kind of interactive UI gate detected inside document content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiGateKind {
    Tablist,
    Disclosure,
    Pagination,
    Switch,
    ModalOverlay,
    VisualCanvas,
}

impl UiGateKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tablist => "tablist",
            Self::Disclosure => "disclosure",
            Self::Switch => "switch",
            Self::Pagination => "pagination",
            Self::ModalOverlay => "modal_overlay",
            Self::VisualCanvas => "visual_canvas",
        }
    }
}

/// Availability of gated content behind a detected UI gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiGatePresence {
    /// All gated items in this descriptor are eligible in-DOM disclosures recoverable via `reveal`.
    InDom,
    /// One or more gated controls have missing, ambiguous, positional-only, or empty panels.
    Unmounted,
    /// Descriptor contains both recoverable in-DOM panels and unmounted controls.
    Mixed,
    /// Visual/opaque surface (`<canvas>`) or modal obstruction.
    Opaque,
}

impl UiGatePresence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InDom => "in_dom",
            Self::Unmounted => "unmounted",
            Self::Mixed => "mixed",
            Self::Opaque => "opaque",
        }
    }
}

/// Read-only descriptor for a gated interactive control or opaque surface inside content landmarks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UiGateDescriptor {
    /// Deterministic identifier (`g_<8hex>`) computed from length-delimited canonical fields.
    pub identifier: String,
    pub kind: UiGateKind,
    pub presence: UiGatePresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_heading: Option<String>,
    /// Visible labels of in-DOM recoverable controls (capped at `MAX_UI_GATE_LABELS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_dom_labels: Vec<String>,
    /// Visible (or accessible, for `Opaque`) labels of unmounted/opaque controls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmounted_labels: Vec<String>,
    /// Total count of currently gated items represented (including items beyond the label cap).
    pub gated_count: usize,
    /// True when `MAX_EXPANDED_PANELS` capped further in-DOM expansion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_label: Option<String>,
    /// Always `true` (page-authored labels and headings are untrusted data).
    pub untrusted_content: bool,
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn push_opt_len_prefixed(buf: &mut Vec<u8>, opt: Option<&str>) {
    match opt {
        Some(s) => {
            buf.push(1);
            push_len_prefixed(buf, s.as_bytes());
        }
        None => buf.push(0),
    }
}

fn push_slice_len_prefixed(buf: &mut Vec<u8>, items: &[String]) {
    buf.extend_from_slice(&(items.len() as u64).to_le_bytes());
    for item in items {
        push_len_prefixed(buf, item.as_bytes());
    }
}

/// Compute a deterministic length-delimited SHA-256 identifier (`g_<8hex>`) for a UI gate.
#[allow(clippy::too_many_arguments)]
pub fn ui_gate_identifier(
    kind: UiGateKind,
    presence: UiGatePresence,
    section_heading: Option<&str>,
    active_label: Option<&str>,
    in_dom_labels: &[String],
    unmounted_labels: &[String],
    capped: bool,
    occurrence_index: usize,
) -> String {
    let mut buf = Vec::with_capacity(128);
    push_len_prefixed(&mut buf, kind.as_str().as_bytes());
    push_len_prefixed(&mut buf, presence.as_str().as_bytes());
    push_opt_len_prefixed(&mut buf, section_heading);
    push_opt_len_prefixed(&mut buf, active_label);
    push_slice_len_prefixed(&mut buf, in_dom_labels);
    push_slice_len_prefixed(&mut buf, unmounted_labels);
    buf.push(u8::from(capped));
    buf.extend_from_slice(&(occurrence_index as u64).to_le_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &buf);
    let b = digest.as_ref();
    format!("g_{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}

fn plural(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("{n} {singular}")
    } else {
        format!("{n} {plural}")
    }
}

/// Sanitizes an untrusted control label for cue output; double quotes become single quotes
/// so labels can be quoted safely.
pub(crate) fn sanitize_cue_label(raw: &str) -> Option<String> {
    let label = super::sanitize_collapsed_text(raw, MAX_UI_GATE_LABEL_BYTES).replace('"', "'");
    (!label.is_empty()).then_some(label)
}

fn collect_cue_labels(visible_labels: &mut Vec<String>, gate: &UiGateDescriptor) {
    let in_dom_labels = match gate.kind {
        UiGateKind::Tablist | UiGateKind::Disclosure => gate.in_dom_labels.as_slice(),
        UiGateKind::Pagination | UiGateKind::Switch => &[],
        // Omit aria-label-only opaque widget names from the cue.
        UiGateKind::ModalOverlay | UiGateKind::VisualCanvas => return,
    };
    for label in in_dom_labels
        .iter()
        .chain(&gate.unmounted_labels)
        .filter_map(|s| sanitize_cue_label(s))
    {
        if visible_labels.len() >= MAX_CUE_LABELS {
            break;
        }
        let quoted = format!("\"{label}\"");
        if !visible_labels.contains(&quoted) {
            visible_labels.push(quoted);
        }
    }
}

/// How a caller can rescue gated panels that are already in the DOM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InDomRescue {
    /// Static rescue does not apply (format `html` or scope `full`).
    Unavailable,
    /// Pass `reveal` on the same acquisition path.
    Reveal,
    /// Re-fetch over the network with `reveal`, rescuing panels without a browser.
    NetworkReveal,
}

impl InDomRescue {
    /// Rescue for a delivered document: unavailable unless the format and scope prune hidden panels.
    pub fn for_document(
        format: OutputFormat,
        scope: ExtractionScope,
        network_acquired: bool,
    ) -> Self {
        if !matches!(format, OutputFormat::Markdown | OutputFormat::Text)
            || scope == ExtractionScope::Full
        {
            Self::Unavailable
        } else if network_acquired {
            Self::NetworkReveal
        } else {
            Self::Reveal
        }
    }

    fn action(self, surface: crate::arguments::Surface, reveal: &str) -> Option<String> {
        match self {
            Self::Unavailable => None,
            Self::Reveal => Some(format!("pass {}", surface.setting("reveal", reveal))),
            Self::NetworkReveal => Some(format!(
                "pass {} {}",
                surface.setting("render", "cronet"),
                surface.setting("reveal", reveal)
            )),
        }
    }
}

/// Formats the `UI-Gated:` cue line with an action spelled for `surface`.
pub fn format_ui_gates_cue(
    gates: &[UiGateDescriptor],
    in_dom_rescue: InDomRescue,
    surface: crate::arguments::Surface,
) -> Option<String> {
    format_ui_gates_cue_with_details(gates, in_dom_rescue, surface, true)
}

/// Formats the `UI-Gated:` cue line, omitting untrusted labels unless `include_details`.
pub fn format_ui_gates_cue_with_details(
    gates: &[UiGateDescriptor],
    in_dom_rescue: InDomRescue,
    surface: crate::arguments::Surface,
    include_details: bool,
) -> Option<String> {
    if gates.is_empty() {
        return None;
    }

    let mut in_dom_tabs = 0usize;
    let mut in_dom_disclosures = 0usize;
    let mut unmounted_tabs = 0usize;
    let mut unmounted_disclosures = 0usize;
    let mut switch_count = 0;
    let mut pagination_count = 0usize;
    let mut modal_count = 0usize;
    let mut canvas_count = 0usize;
    let mut any_capped = false;

    let mut visible_labels: Vec<String> = Vec::new();

    for gate in gates {
        any_capped |= gate.capped;
        if include_details {
            collect_cue_labels(&mut visible_labels, gate);
        }
        match gate.kind {
            UiGateKind::Tablist => match gate.presence {
                UiGatePresence::InDom => in_dom_tabs += gate.gated_count,
                UiGatePresence::Unmounted | UiGatePresence::Opaque => {
                    unmounted_tabs += gate.gated_count;
                }
                UiGatePresence::Mixed => {
                    in_dom_tabs += gate.in_dom_labels.len();
                    unmounted_tabs += gate.gated_count.saturating_sub(gate.in_dom_labels.len());
                }
            },
            UiGateKind::Disclosure => match gate.presence {
                UiGatePresence::InDom => in_dom_disclosures += gate.gated_count,
                UiGatePresence::Unmounted | UiGatePresence::Opaque => {
                    unmounted_disclosures += gate.gated_count;
                }
                UiGatePresence::Mixed => {
                    in_dom_disclosures += gate.in_dom_labels.len();
                    unmounted_disclosures +=
                        gate.gated_count.saturating_sub(gate.in_dom_labels.len());
                }
            },
            UiGateKind::Switch => switch_count += gate.gated_count,
            UiGateKind::Pagination => {
                pagination_count += gate.gated_count;
            }
            UiGateKind::ModalOverlay => modal_count += gate.gated_count,
            UiGateKind::VisualCanvas => canvas_count += gate.gated_count,
        }
    }

    let has_unmounted = unmounted_tabs + unmounted_disclosures > 0;
    let has_opaque = switch_count + pagination_count + modal_count + canvas_count > 0;
    let in_dom_total = in_dom_tabs + in_dom_disclosures;

    let mut summary_parts = Vec::new();
    if in_dom_tabs > 0 {
        summary_parts.push(format!("{} in DOM", plural(in_dom_tabs, "tab", "tabs")));
    }
    if in_dom_disclosures > 0 {
        summary_parts.push(format!(
            "{} in DOM",
            plural(in_dom_disclosures, "disclosure", "disclosures")
        ));
    }
    if unmounted_tabs > 0 {
        summary_parts.push(plural(unmounted_tabs, "unmounted tab", "unmounted tabs"));
    }
    if unmounted_disclosures > 0 {
        summary_parts.push(plural(
            unmounted_disclosures,
            "unmounted disclosure",
            "unmounted disclosures",
        ));
    }
    if switch_count > 0 {
        summary_parts.push(plural(switch_count, "switch", "switches"));
    }
    if pagination_count > 0 {
        summary_parts.push(plural(
            pagination_count,
            "load-more control",
            "load-more controls",
        ));
    }
    if modal_count > 0 {
        summary_parts.push(plural(modal_count, "modal overlay", "modal overlays"));
    }
    if canvas_count > 0 {
        summary_parts.push(plural(canvas_count, "visual canvas", "visual canvases"));
    }
    if summary_parts.is_empty() {
        return None;
    }

    let action = if any_capped && !has_unmounted {
        return Some(format!(
            "UI-Gated: {} additional in-DOM panels omitted by {MAX_EXPANDED_PANELS}-panel cap",
            in_dom_total
        ));
    } else if !any_capped
        && in_dom_total > 0
        && !has_unmounted
        && in_dom_rescue != InDomRescue::Unavailable
    {
        let reveal = match (in_dom_tabs > 0, in_dom_disclosures > 0) {
            (true, true) => "all",
            (false, true) => "disclosures",
            _ => "tabs",
        };
        in_dom_rescue.action(surface, reveal)
    } else if has_unmounted || has_opaque {
        Some(
            match (
                unmounted_tabs + in_dom_tabs > 0,
                unmounted_disclosures + in_dom_disclosures > 0,
            ) {
                (true, true) => surface.fetch_action("reveal", "all"),
                (true, false) => surface.fetch_action("reveal", "tabs"),
                (false, true) => surface.fetch_action("reveal", "disclosures"),
                (false, false) => match surface {
                    crate::arguments::Surface::CliFetch => {
                        "escalate to browser or attach via --no-navigate"
                    }
                    crate::arguments::Surface::CliExtract
                    | crate::arguments::Surface::CliSearch => {
                        "escalate to browser or attach via pleb fetch --no-navigate"
                    }
                    crate::arguments::Surface::McpFetch => {
                        "escalate to browser or attach via no_navigate=true"
                    }
                    crate::arguments::Surface::McpExtract
                    | crate::arguments::Surface::McpSearch
                    | crate::arguments::Surface::McpCrawl
                    | crate::arguments::Surface::McpMap
                    | crate::arguments::Surface::McpStatus => {
                        "escalate to browser or attach via pleb_fetch no_navigate=true"
                    }
                }
                .to_string(),
            },
        )
    } else if matches!(
        surface,
        crate::arguments::Surface::McpFetch | crate::arguments::Surface::McpExtract
    ) {
        None
    } else {
        Some("pass --json for gate details".to_string())
    };

    let summary = summary_parts.join(", ");
    let head = match action {
        Some(action) => format!("UI-Gated: {summary} ({action})"),
        None => format!("UI-Gated: {summary}"),
    };
    let mut full = if visible_labels.is_empty() {
        head
    } else {
        format!("{head} | untrusted labels: {}", visible_labels.join(", "))
    };
    if full.len() > MAX_CUE_BYTES {
        let cut = floor_char_boundary(&full, MAX_CUE_BYTES - 3);
        full.truncate(cut);
        full.push_str("...");
    }
    Some(full)
}

// ── Single-pass O(N) disclosure & UI-gate analyzer ─────────────

/// What gate planning found beyond the gates themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GateNotes {
    /// `MAX_EXPANDED_PANELS` stopped a requested reveal short.
    pub(crate) reveal_capped: bool,
    /// Bytes of text inside the content root that the page closes with CSS, a
    /// hiding class or `hidden`, and that no gate names and no reveal reached.
    pub(crate) withheld_hidden_bytes: usize,
}

pub(crate) struct DisclosurePlan {
    unresolved_trigger: bool,
    pub(crate) notes: GateNotes,
    pub(crate) baseline_root_id: Option<NodeId>,
    pub(crate) baseline_root_bytes: usize,
    pub(crate) rescued_panels: HashMap<NodeId, RescuedPanelMeta>,
    pub(crate) pending_gates: Vec<PendingUiGate>,
}

pub(crate) struct PendingUiGate {
    kind: UiGateKind,
    section_heading: Option<String>,
    active_label: Option<String>,
    capped: bool,
    opaque_only: bool,
    items: Vec<PendingGateItem>,
}

enum PendingGateItem {
    Expanded {
        panel_ids: Vec<NodeId>,
        label: String,
    },
    InDom {
        label: String,
    },
    Unmounted {
        label: String,
    },
    Opaque {
        label: Option<String>,
    },
}

struct NodeAnalysis {
    panel_style: PanelStyle,
    heading_or_landmark: bool,
    has_table: bool,
    enter: u32,
    exit: u32,
    visibility: ElementVisibility,
    has_boilerplate_attr: bool,
    in_boilerplate_ancestor: bool,
    enclosing_landmark: Option<NodeId>,
    nearest_tablist: Option<NodeId>,
    ancestor_hard_excluded: bool,
    nearest_hidden_ancestor: Option<NodeId>,
    visible_text_bytes: usize,
    structural_text_bytes: usize,
    /// Text under a block the page closes outright, boilerplate and cloaked text aside.
    closed_text_bytes: usize,
}

#[derive(Clone)]
struct TabCandidate {
    node_id: NodeId,
    group_key: TabGroupKey,
    heading_level: u8,
    section_heading: Option<String>,
    aria_selected: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TabGroupKey {
    Tablist(NodeId),
    Parent(NodeId),
}

struct DisclosureCandidate {
    node_id: NodeId,
    heading_level: u8,
    section_heading: Option<String>,
    /// A plain button with no ARIA state. It is a trigger only if a closed
    /// panel directly follows it.
    implicit: bool,
}

struct ControlCandidate {
    node_id: NodeId,
    section_heading: Option<String>,
}

struct CanvasCandidate {
    node_id: NodeId,
    section_heading: Option<String>,
    enclosing_section: Option<NodeId>,
}

struct AnalyzerState<'a> {
    stylesheet: &'a StaticStylesheet,
    /// Maps each element `id` to `Some(node_id)` when unique, or `None` when duplicated.
    ids: HashMap<&'a str, Option<NodeId>>,
    aria_labelledby_panels: HashMap<&'a str, Vec<NodeId>>,
    nodes: HashMap<NodeId, NodeAnalysis>,
    baseline_metrics: HashMap<NodeId, NodeMetrics>,
    collect_baseline_metrics: bool,
    tabs: Vec<TabCandidate>,
    tabpanels: HashSet<NodeId>,
    disclosure_buttons: Vec<DisclosureCandidate>,
    switches: Vec<ControlCandidate>,
    labels: HashMap<&'a str, NodeId>,
    pagination_buttons: Vec<ControlCandidate>,
    open_modals: Vec<ControlCandidate>,
    canvases: Vec<CanvasCandidate>,
    seq: u32,
    current_heading_level: u8,
    current_section_heading: Option<String>,
    parent_tab_counts: HashMap<NodeId, usize>,
}

impl<'a> AnalyzerState<'a> {
    #[inline]
    fn unique_id(&self, id: &str) -> Option<NodeId> {
        self.ids.get(id).copied().flatten()
    }
}

#[derive(Clone, Copy)]
struct WalkContext {
    enclosing_landmark: Option<NodeId>,
    enclosing_section: Option<NodeId>,
    nearest_tablist: Option<NodeId>,
    nearest_hidden_ancestor: Option<NodeId>,
    in_boilerplate: bool,
    in_form: bool,
    /// Inside a form that starts within the content landmark. A form that
    /// wraps the whole page, as server-side frameworks emit, does not count.
    in_content_form: bool,
    in_radio: bool,
    ancestor_hard_excluded: bool,
    in_link: bool,
    in_code: bool,
    in_visible_subtree: bool,
    in_structural_subtree: bool,
    in_closed_block: bool,
}

pub(crate) fn plan_disclosures_and_gates(
    doc: &Html,
    mode: ExtractionScope,
    reveal: RevealPolicy,
    format: OutputFormat,
    stylesheet: &StaticStylesheet,
) -> DisclosurePlan {
    if !matches!(mode, ExtractionScope::Clean | ExtractionScope::Article) {
        return DisclosurePlan {
            unresolved_trigger: false,
            notes: GateNotes::default(),
            baseline_root_id: None,
            baseline_root_bytes: 0,
            rescued_panels: HashMap::new(),
            pending_gates: Vec::new(),
        };
    }

    let effective_reveal = match format {
        OutputFormat::Markdown | OutputFormat::Text => reveal,
        OutputFormat::Html => RevealPolicy::None,
    };

    let mut state = AnalyzerState {
        stylesheet,
        ids: HashMap::new(),
        aria_labelledby_panels: HashMap::new(),
        nodes: HashMap::new(),
        baseline_metrics: HashMap::new(),
        collect_baseline_metrics: mode == ExtractionScope::Article,
        tabs: Vec::new(),
        tabpanels: HashSet::new(),
        disclosure_buttons: Vec::new(),
        switches: Vec::new(),
        labels: HashMap::new(),
        pagination_buttons: Vec::new(),
        open_modals: Vec::new(),
        canvases: Vec::new(),
        seq: 0,
        current_heading_level: 2,
        current_section_heading: None,
        parent_tab_counts: HashMap::new(),
    };

    let root_ctx = WalkContext {
        enclosing_landmark: None,
        enclosing_section: None,
        nearest_tablist: None,
        nearest_hidden_ancestor: None,
        in_boilerplate: false,
        in_form: false,
        in_content_form: false,
        in_radio: false,
        ancestor_hard_excluded: false,
        in_link: false,
        in_code: false,
        in_visible_subtree: true,
        in_structural_subtree: true,
        in_closed_block: false,
    };

    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        analyze_tree(root, root_ctx, &mut state);
    }

    // A modal can make the whole application inert, including tab panels.
    if state.open_modals.iter().any(|modal| {
        state.nodes.get(&modal.node_id).is_some_and(|m| {
            m.visibility == ElementVisibility::Visible
                && !m.ancestor_hard_excluded
                && m.nearest_hidden_ancestor.is_none()
        })
    }) {
        for (id, meta) in &mut state.nodes {
            if doc
                .tree
                .get(*id)
                .and_then(|n| n.value().as_element())
                .is_some_and(|e| e.attr("inert").is_some())
            {
                meta.visibility = ElementVisibility::HardExcluded;
            }
        }
    }
    let baseline_root_id = select_root_id(doc, mode, &state.baseline_metrics);
    let baseline_root_bytes = state
        .baseline_metrics
        .get(&baseline_root_id)
        .map_or(0, |m| m.prose_bytes + m.code_bytes);
    let doc_has_landmark = doc_has_content_landmark(doc);

    let mut rescued_panels: HashMap<NodeId, RescuedPanelMeta> = HashMap::new();
    let mut claimed_panels: HashSet<NodeId> = HashSet::new();
    // Closed panels a gate reports as recoverable with `--reveal`.
    let mut named_panels: HashSet<NodeId> = HashSet::new();
    let mut rescued_hidden_count = 0usize;
    let mut pending_gates: Vec<PendingUiGate> = Vec::new();

    let mut unresolved_trigger = false;
    // 1. Resolve tablists in document order.
    let mut tab_groups: Vec<TabGroupKey> = Vec::new();
    let mut grouped_tabs: HashMap<TabGroupKey, Vec<TabCandidate>> = HashMap::new();
    for tab in &state.tabs {
        if let TabGroupKey::Parent(pid) = tab.group_key {
            if state.parent_tab_counts.get(&pid).copied().unwrap_or(0) < 2
                && resolve_tab_panel(
                    doc,
                    tab.node_id,
                    baseline_root_id,
                    doc_has_landmark,
                    &state,
                    &claimed_panels,
                )
                .is_none()
            {
                // A lone unpaired tab may mount its panel only on activation.
                unresolved_trigger |= effective_reveal.reveals_tabs()
                    && tab.aria_selected != Some(true)
                    && state.nodes.get(&tab.node_id).is_some_and(|meta| {
                        is_visible_in_landmark_control(
                            meta,
                            baseline_root_id,
                            doc_has_landmark,
                            &state.nodes,
                        )
                    });
                continue;
            }
        }
        if !grouped_tabs.contains_key(&tab.group_key) {
            tab_groups.push(tab.group_key);
        }
        grouped_tabs
            .entry(tab.group_key)
            .or_default()
            .push(tab.clone());
    }

    for group_key in tab_groups {
        let Some(group) = grouped_tabs.get(&group_key) else {
            continue;
        };
        let mut eligible_tabs: Vec<(&TabCandidate, String)> = Vec::new();
        for tab in group {
            let Some(t_meta) = state.nodes.get(&tab.node_id) else {
                continue;
            };
            if !is_visible_in_landmark_control(
                t_meta,
                baseline_root_id,
                doc_has_landmark,
                &state.nodes,
            ) {
                continue;
            }
            let Some(node) = doc.tree.get(tab.node_id) else {
                continue;
            };
            if let Some(label) = extract_bounded_visible_text_with_stylesheet(
                node,
                MAX_UI_GATE_LABEL_BYTES,
                state.stylesheet,
            )
            .or_else(|| {
                node.value()
                    .as_element()?
                    .attr("aria-label")
                    .and_then(sanitize_cue_label)
            }) {
                eligible_tabs.push((tab, label));
            } else if tab.aria_selected != Some(true) {
                unresolved_trigger |= effective_reveal.reveals_tabs();
            }
        }
        if eligible_tabs.is_empty() {
            continue;
        }

        let any_selected = eligible_tabs
            .iter()
            .any(|(t, _)| t.aria_selected == Some(true));
        let active_label = eligible_tabs
            .iter()
            .find(|(t, _)| t.aria_selected == Some(true))
            .map(|(_, l)| l.clone());
        let group_heading_level = (eligible_tabs[0].0.heading_level + 1).clamp(2, 6);
        let group_section = eligible_tabs[0].0.section_heading.clone();

        let mut active_panel_candidate: Option<(NodeId, String)> = None;
        let mut expanded_any_hidden_in_group = false;
        let mut items: Vec<PendingGateItem> = Vec::new();
        let mut group_capped = false;

        for (tab, label) in &eligible_tabs {
            let resolved_panel = resolve_tab_panel(
                doc,
                tab.node_id,
                baseline_root_id,
                doc_has_landmark,
                &state,
                &claimed_panels,
            );

            if tab.aria_selected == Some(true) {
                if let Some(p_id) = resolved_panel {
                    if let Some(p_meta) = state.nodes.get(&p_id) {
                        if p_meta.visibility == ElementVisibility::Visible
                            && p_meta.nearest_hidden_ancestor.is_none()
                        {
                            active_panel_candidate = Some((p_id, label.clone()));
                        }
                    }
                }
                continue;
            }
            if !any_selected {
                // Without `aria-selected="true"`, treat visible paired panels as active and hidden ones as gated.
                if let Some(p_id) = resolved_panel {
                    if let Some(p_meta) = state.nodes.get(&p_id) {
                        if p_meta.visibility == ElementVisibility::Visible
                            && p_meta.nearest_hidden_ancestor.is_none()
                        {
                            if active_panel_candidate.is_none() {
                                active_panel_candidate = Some((p_id, label.clone()));
                            }
                            continue;
                        }
                    }
                } else if tab.aria_selected != Some(false) {
                    // Keep ambiguous controls out of public gate counts while
                    // allowing a browser to inspect a dynamically mounted group.
                    unresolved_trigger |= effective_reveal.reveals_tabs();
                    continue;
                }
            }

            let Some(p_id) = resolved_panel else {
                items.push(PendingGateItem::Unmounted {
                    label: label.clone(),
                });
                continue;
            };
            let Some(p_meta) = state.nodes.get(&p_id) else {
                items.push(PendingGateItem::Unmounted {
                    label: label.clone(),
                });
                continue;
            };

            if p_meta.visibility == ElementVisibility::Visible
                && p_meta.nearest_hidden_ancestor.is_none()
            {
                continue;
            }

            let chain_ok = hidden_ancestors_all_rescued(p_meta, &state.nodes, &rescued_panels);
            let panel_eligible = !p_meta.ancestor_hard_excluded
                && p_meta.visibility != ElementVisibility::HardExcluded
                && chain_ok
                && p_meta.structural_text_bytes >= 1;

            if !panel_eligible {
                items.push(PendingGateItem::Unmounted {
                    label: label.clone(),
                });
                continue;
            }

            if effective_reveal.reveals_tabs() && rescued_hidden_count < MAX_EXPANDED_PANELS {
                rescued_hidden_count += 1;
                expanded_any_hidden_in_group = true;
                claimed_panels.insert(p_id);
                rescued_panels.insert(
                    p_id,
                    RescuedPanelMeta {
                        kind: RescuedPanelKind::Tab,
                        label: label.clone(),
                        was_hidden: true,
                        heading_level: group_heading_level,
                        inner_heading_shift: 0,
                    },
                );
                items.push(PendingGateItem::Expanded {
                    panel_ids: vec![p_id],
                    label: label.clone(),
                });
            } else {
                if effective_reveal.reveals_tabs() {
                    group_capped = true;
                }
                named_panels.insert(p_id);
                items.push(PendingGateItem::InDom {
                    label: label.clone(),
                });
            }
        }

        if expanded_any_hidden_in_group {
            if let Some((act_id, act_label)) = active_panel_candidate {
                rescued_panels.entry(act_id).or_insert_with(|| {
                    claimed_panels.insert(act_id);
                    RescuedPanelMeta {
                        kind: RescuedPanelKind::Tab,
                        label: act_label,
                        was_hidden: false,
                        heading_level: group_heading_level,
                        inner_heading_shift: 0,
                    }
                });
            }
        }

        if !items.is_empty() {
            pending_gates.push(PendingUiGate {
                kind: UiGateKind::Tablist,
                section_heading: group_section,
                active_label,
                capped: group_capped,
                opaque_only: false,
                items,
            });
        }
    }

    // 2. Resolve disclosure buttons. `auto` expands them only when the panels would
    // supply most of the page's text, and never asks a browser for more.
    let scope = DisclosureScope {
        doc,
        mode,
        state: &state,
        baseline_root_id,
        doc_has_landmark,
        flat_run_dirs: std::cell::RefCell::new(HashMap::new()),
        complete_previews: std::cell::OnceCell::new(),
    };
    let mut ledger = RescueLedger {
        rescued_panels,
        claimed_panels,
        named_panels,
        hidden_count: rescued_hidden_count,
    };
    let (disclosure_gates, disclosure_unresolved) = if effective_reveal == RevealPolicy::Auto {
        let pruned = resolve_disclosures(&scope, false, &mut ledger);
        let has_in_dom_panel = pruned.0.iter().any(|gate| {
            gate.items
                .iter()
                .any(|item| matches!(item, PendingGateItem::InDom { .. }))
        });
        let mut trial = ledger.clone();
        match has_in_dom_panel.then(|| resolve_disclosures(&scope, true, &mut trial)) {
            Some((gates, _))
                if hidden_disclosures_dominate(&state, baseline_root_id, &trial.rescued_panels) =>
            {
                ledger = trial;
                (gates, false)
            }
            _ => pruned,
        }
    } else {
        resolve_disclosures(&scope, effective_reveal.reveals_disclosures(), &mut ledger)
    };
    pending_gates.extend(disclosure_gates);
    unresolved_trigger |= disclosure_unresolved;
    let withheld_hidden_bytes = unnamed_closed_text_bytes(
        &state,
        baseline_root_id,
        ledger
            .rescued_panels
            .keys()
            .chain(&ledger.named_panels)
            .copied(),
    );
    let rescued_panels = ledger.rescued_panels;

    // Switches are descriptive only. Never treat them as clickable disclosures.
    for switch in &state.switches {
        let Some(meta) = state.nodes.get(&switch.node_id) else {
            continue;
        };
        if !is_visible_in_landmark_control(meta, baseline_root_id, true, &state.nodes) {
            continue;
        }
        let Some(node) = doc.tree.get(switch.node_id) else {
            continue;
        };
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let label = el
            .attr("aria-label")
            .and_then(sanitize_cue_label)
            .or_else(|| {
                extract_bounded_visible_text_with_stylesheet(
                    node,
                    MAX_UI_GATE_LABEL_BYTES,
                    state.stylesheet,
                )
            })
            .or_else(|| {
                let id = el.attr("id")?;
                if state.unique_id(id) != Some(node.id()) {
                    return None;
                }
                let label_id = *state.labels.get(id)?;
                let label_meta = state.nodes.get(&label_id)?;
                if label_meta.enclosing_landmark != meta.enclosing_landmark
                    || label_meta.ancestor_hard_excluded
                {
                    return None;
                }
                extract_bounded_visible_text_with_stylesheet(
                    doc.tree.get(label_id)?,
                    MAX_UI_GATE_LABEL_BYTES,
                    state.stylesheet,
                )
            });
        if let Some(label) = label {
            let role = el.attr("role").map(str::trim);
            let id = el.attr("id").unwrap_or_default();
            if role == Some("radio") {
                let billing_context = node
                    .ancestors()
                    .take(3)
                    .filter_map(|n| n.value().as_element())
                    .flat_map(|e| [e.attr("aria-label"), e.attr("id"), e.attr("class")])
                    .flatten()
                    .filter(|s| s.len() <= 512)
                    .any(billing_cue);
                if !billing_context && !billing_cue(&label) && !billing_cue(id) {
                    continue;
                }
            } else if role != Some("switch")
                && ![id, &label].iter().any(|s| {
                    s.split(|c: char| !c.is_alphanumeric()).any(|word| {
                        matches!(
                            word.to_ascii_lowercase().as_str(),
                            "billing"
                                | "pricing"
                                | "monthly"
                                | "annual"
                                | "yearly"
                                | "plan"
                                | "annually"
                        )
                    })
                })
            {
                continue;
            }
            pending_gates.push(PendingUiGate {
                kind: UiGateKind::Switch,
                section_heading: switch.section_heading.clone(),
                active_label: None,
                capped: false,
                opaque_only: false,
                items: vec![PendingGateItem::Unmounted { label }],
            });
        }
    }

    // 3. Pagination controls.
    for pag in &state.pagination_buttons {
        let Some(meta) = state.nodes.get(&pag.node_id) else {
            continue;
        };
        if !is_visible_in_landmark_control(meta, baseline_root_id, doc_has_landmark, &state.nodes) {
            continue;
        }
        let Some(node) = doc.tree.get(pag.node_id) else {
            continue;
        };
        let Some(label) = extract_bounded_visible_text_with_stylesheet(
            node,
            MAX_UI_GATE_LABEL_BYTES,
            state.stylesheet,
        ) else {
            continue;
        };
        if is_pagination_label(&label) {
            pending_gates.push(PendingUiGate {
                kind: UiGateKind::Pagination,
                section_heading: pag.section_heading.clone(),
                active_label: None,
                capped: false,
                opaque_only: false,
                items: vec![PendingGateItem::Unmounted { label }],
            });
        }
    }

    // 4. Open modal overlays blocking sparse prose.
    let root_total_visible = state
        .nodes
        .get(&baseline_root_id)
        .map(|m| m.visible_text_bytes)
        .unwrap_or(0);
    for modal in &state.open_modals {
        let Some(m_meta) = state.nodes.get(&modal.node_id) else {
            continue;
        };
        if !node_inside(m_meta, baseline_root_id, &state.nodes)
            || m_meta.has_boilerplate_attr
            || m_meta.ancestor_hard_excluded
            || m_meta.nearest_hidden_ancestor.is_some()
            || m_meta.visibility != ElementVisibility::Visible
        {
            continue;
        }
        let modal_visible = m_meta.visible_text_bytes;
        let non_dialog_prose = root_total_visible.saturating_sub(modal_visible);
        if non_dialog_prose < 400 {
            let label = doc.tree.get(modal.node_id).and_then(|n| {
                extract_heading_inside(n, MAX_UI_GATE_LABEL_BYTES, state.stylesheet).or_else(|| {
                    n.value()
                        .as_element()
                        .and_then(|el| el.attr("aria-label"))
                        .and_then(sanitize_cue_label)
                })
            });
            pending_gates.push(PendingUiGate {
                kind: UiGateKind::ModalOverlay,
                section_heading: modal.section_heading.clone(),
                active_label: None,
                capped: false,
                opaque_only: true,
                items: vec![PendingGateItem::Opaque { label }],
            });
        }
    }

    // 5. Visual canvases in sparse sections/landmarks.
    let mut qualifying_canvases: Vec<(&CanvasCandidate, Option<String>)> = Vec::new();
    for canvas in &state.canvases {
        let Some(c_meta) = state.nodes.get(&canvas.node_id) else {
            continue;
        };
        if !is_visible_in_landmark_control(c_meta, baseline_root_id, doc_has_landmark, &state.nodes)
        {
            continue;
        }
        let Some(node) = doc.tree.get(canvas.node_id) else {
            continue;
        };
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let large_dims = el
            .attr("width")
            .and_then(parse_html_dimension)
            .is_some_and(|w| w >= 200)
            && el
                .attr("height")
                .and_then(parse_html_dimension)
                .is_some_and(|h| h >= 120);
        let role_img = el
            .attr("role")
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("img"));
        let aria_label = el.attr("aria-label").and_then(sanitize_cue_label);
        if large_dims || role_img || aria_label.is_some() {
            qualifying_canvases.push((canvas, aria_label));
        }
    }

    let canvas_count = qualifying_canvases.len();
    for (canvas, label) in qualifying_canvases {
        let section_prose = canvas
            .enclosing_section
            .and_then(|sid| state.nodes.get(&sid))
            .map(|m| m.visible_text_bytes)
            .unwrap_or(root_total_visible);
        if section_prose < 600 || canvas_count >= 2 {
            pending_gates.push(PendingUiGate {
                kind: UiGateKind::VisualCanvas,
                section_heading: canvas.section_heading.clone(),
                active_label: None,
                capped: false,
                opaque_only: true,
                items: vec![PendingGateItem::Opaque { label }],
            });
        }
    }

    let reveal_capped = pending_gates.iter().any(|g| g.capped);
    let mut rescued_panels = rescued_panels;
    nest_inner_headings(doc, &state.nodes, &mut rescued_panels);

    DisclosurePlan {
        unresolved_trigger,
        notes: GateNotes {
            reveal_capped,
            withheld_hidden_bytes,
        },
        baseline_root_id: Some(baseline_root_id),
        baseline_root_bytes,
        rescued_panels,
        pending_gates,
    }
}

/// A rescued panel's heading sits one level below the heading above it, while
/// the panel's own headings keep the page's levels. Record how far those move
/// down so the shallowest lands one level below the panel heading and the
/// panel's text stays inside its section.
fn nest_inner_headings(
    doc: &Html,
    nodes: &HashMap<NodeId, NodeAnalysis>,
    rescued_panels: &mut HashMap<NodeId, RescuedPanelMeta>,
) {
    let shifts: Vec<(NodeId, u8)> = rescued_panels
        .iter()
        .filter_map(|(&panel_id, meta)| {
            let panel = doc.tree.get(panel_id)?;
            if !should_emit_rescued_heading(panel, meta) {
                return None;
            }
            // A nested rescued panel answers for the headings inside it.
            let owned_by_panel = |node: NodeRef<'_>| {
                node.ancestors()
                    .map(|ancestor| ancestor.id())
                    .take_while(|&id| id != panel_id)
                    .all(|id| !rescued_panels.contains_key(&id))
            };
            // Headings that stay pruned do not set the depth of those that render.
            let renders = |node: NodeRef<'_>| {
                nodes.get(&node.id()).is_some_and(|analysis| {
                    !analysis.ancestor_hard_excluded
                        && hidden_ancestors_all_rescued(analysis, nodes, rescued_panels)
                })
            };
            let shallowest = panel
                .descendants()
                .skip(1)
                .filter_map(|node| {
                    let level = match rescued_panels.get(&node.id()) {
                        Some(nested) => should_emit_rescued_heading(node, nested)
                            .then(|| nested.heading_level.clamp(2, 6))?,
                        None => {
                            let tag = node.value().as_element()?.name();
                            let shown = || {
                                nodes.get(&node.id()).is_some_and(|analysis| {
                                    analysis.visibility == ElementVisibility::Visible
                                }) && node
                                    .descendants()
                                    .filter_map(|n| n.value().as_text())
                                    .any(|text| !text.trim().is_empty())
                            };
                            (is_heading_tag(tag) && shown()).then(|| tag.as_bytes()[1] - b'0')?
                        }
                    };
                    (owned_by_panel(node) && renders(node)).then_some(level)
                })
                .min()?;
            let shift = (meta.heading_level.clamp(2, 6) + 1).saturating_sub(shallowest);
            (shift > 0).then_some((panel_id, shift))
        })
        .collect();
    for (panel_id, shift) in shifts {
        if let Some(meta) = rescued_panels.get_mut(&panel_id) {
            meta.inner_heading_shift = shift;
        }
    }
}

/// Panels rescued or claimed so far while planning.
#[derive(Clone)]
struct RescueLedger {
    rescued_panels: HashMap<NodeId, RescuedPanelMeta>,
    claimed_panels: HashSet<NodeId>,
    named_panels: HashSet<NodeId>,
    hidden_count: usize,
}

fn sum_outermost_spans(mut spans: Vec<(u32, u32, usize)>) -> usize {
    spans.sort_unstable();
    let mut covered = 0usize;
    let mut covered_exit = None;
    for (enter, exit, bytes) in spans {
        if covered_exit.is_none_or(|end| enter > end) {
            covered += bytes;
            covered_exit = Some(exit);
        }
    }
    covered
}

/// Text the page closes inside the content root that lies outside every
/// `accounted` panel: nothing names it and no reveal reaches it. Nested panels
/// count once, through their outermost.
fn unnamed_closed_text_bytes(
    state: &AnalyzerState<'_>,
    baseline_root_id: NodeId,
    accounted: impl Iterator<Item = NodeId>,
) -> usize {
    let Some(root) = state.nodes.get(&baseline_root_id) else {
        return 0;
    };
    let spans: Vec<(u32, u32, usize)> = accounted
        .filter_map(|id| state.nodes.get(&id))
        .filter(|meta| node_inside(meta, baseline_root_id, &state.nodes))
        .map(|meta| (meta.enter, meta.exit, meta.closed_text_bytes))
        .collect();
    root.closed_text_bytes
        .saturating_sub(sum_outermost_spans(spans))
}

struct DisclosureScope<'s, 'd> {
    doc: &'d Html,
    mode: ExtractionScope,
    state: &'s AnalyzerState<'d>,
    baseline_root_id: NodeId,
    doc_has_landmark: bool,
    flat_run_dirs: std::cell::RefCell<HashMap<NodeId, Option<bool>>>,
    complete_previews: std::cell::OnceCell<HashSet<NodeId>>,
}

/// Hidden disclosure text below this size never triggers the `auto` reveal.
const AUTO_REVEAL_MIN_HIDDEN_BYTES: usize = 400;

/// Whether the text hidden in the rescued disclosure panels is at least as large as the
/// text the baseline root already shows. Nested panels count once, through their outermost.
fn hidden_disclosures_dominate(
    state: &AnalyzerState<'_>,
    baseline_root_id: NodeId,
    rescued_panels: &HashMap<NodeId, RescuedPanelMeta>,
) -> bool {
    let Some(root) = state.nodes.get(&baseline_root_id) else {
        return false;
    };
    let spans: Vec<(u32, u32, usize)> = rescued_panels
        .iter()
        .filter(|(_, meta)| meta.kind == RescuedPanelKind::Disclosure)
        .filter_map(|(id, _)| state.nodes.get(id))
        .map(|m| {
            (
                m.enter,
                m.exit,
                m.structural_text_bytes.saturating_sub(m.visible_text_bytes),
            )
        })
        .collect();
    let hidden = sum_outermost_spans(spans);
    hidden >= AUTO_REVEAL_MIN_HIDDEN_BYTES && hidden >= root.visible_text_bytes
}

/// Resolves disclosure buttons (`aria-expanded="false"`, no `aria-haspopup`) into gates
/// grouped by section heading. `reveal` expands eligible panels into `ledger`. The flag
/// reports a requested control that only a browser can resolve.
fn resolve_disclosures(
    scope: &DisclosureScope<'_, '_>,
    reveal: bool,
    ledger: &mut RescueLedger,
) -> (Vec<PendingUiGate>, bool) {
    let DisclosureScope {
        doc,
        mode,
        state,
        baseline_root_id,
        doc_has_landmark,
        complete_previews,
        ..
    } = scope;
    let (mode, baseline_root_id, doc_has_landmark) = (*mode, *baseline_root_id, *doc_has_landmark);
    let mut gates = Vec::new();
    let mut unresolved = false;
    // Explicit references win regardless of document order. Count all plausible
    // implicit owners, even if one control itself has two neighbors.
    let mut reserved = HashSet::new();
    let mut owners = HashMap::new();
    for disc in &state.disclosure_buttons {
        let Some(node) = doc.tree.get(disc.node_id) else {
            continue;
        };
        if let Some(ids) = node
            .value()
            .as_element()
            .and_then(|e| e.attr("aria-controls"))
        {
            reserved.extend(ids.split_whitespace().filter_map(|id| state.unique_id(id)));
        } else if state.nodes.get(&disc.node_id).is_some_and(|meta| {
            is_visible_in_landmark_control(meta, baseline_root_id, doc_has_landmark, &state.nodes)
        }) {
            for panel in disclosure_neighbors(node, scope, disc.implicit)
                .into_iter()
                .flatten()
            {
                *owners.entry(panel).or_insert(0usize) += 1;
            }
        }
    }
    reserved.extend(
        owners
            .into_iter()
            .filter_map(|(id, count)| (count > 1).then_some(id)),
    );
    let mut pending_disclosures: Option<PendingUiGate> = None;
    for disc in &state.disclosure_buttons {
        let Some(c_meta) = state.nodes.get(&disc.node_id) else {
            continue;
        };
        if !is_visible_in_landmark_control(c_meta, baseline_root_id, doc_has_landmark, &state.nodes)
        {
            continue;
        }
        let Some(c_node) = doc.tree.get(disc.node_id) else {
            continue;
        };
        // An ordinary button is a trigger only for a closed panel right after it.
        if disc.implicit
            && disclosure_neighbors(c_node, scope, true).is_none_or(|panels| panels.is_empty())
        {
            continue;
        }
        let Some(label) = extract_bounded_visible_text_with_stylesheet(
            c_node,
            MAX_UI_GATE_LABEL_BYTES,
            state.stylesheet,
        ) else {
            unresolved |= reveal && !disc.implicit;
            continue;
        };
        let targets = resolve_disclosure_targets(
            c_node,
            c_meta,
            scope,
            &ledger.claimed_panels,
            &reserved,
            disc.implicit,
        );
        if disc.implicit && targets.is_none() {
            continue;
        }

        let mut flush_group = false;
        if let Some(ref current) = pending_disclosures {
            if current.section_heading != disc.section_heading {
                flush_group = true;
            }
        }
        if flush_group {
            if let Some(g) = pending_disclosures.take() {
                if !g.items.is_empty() {
                    gates.push(g);
                }
            }
        }
        let group = pending_disclosures.get_or_insert_with(|| PendingUiGate {
            kind: UiGateKind::Disclosure,
            section_heading: disc.section_heading.clone(),
            active_label: None,
            capped: false,
            opaque_only: false,
            items: Vec::new(),
        });

        match targets {
            Some(panel_ids) if !panel_ids.is_empty() => {
                // Height-only table previews already render all rows. Keep
                // real hidden panels (including hidden rows) eligible.
                if panel_ids.iter().all(|pid| {
                    let pm = &state.nodes[pid];
                    pm.panel_style == PanelStyle::Collapsed
                        && pm.has_table
                        && pm.visibility == ElementVisibility::Visible
                        && pm.nearest_hidden_ancestor.is_none()
                        && complete_previews
                            .get_or_init(|| {
                                super::dom::surviving_preview_nodes(
                                    doc,
                                    mode,
                                    baseline_root_id,
                                    state.stylesheet,
                                )
                            })
                            .contains(pid)
                }) {
                    continue;
                }
                let all_eligible = panel_ids.iter().all(|pid| {
                    let Some(pm) = state.nodes.get(pid) else {
                        return false;
                    };
                    let chain_ok =
                        hidden_ancestors_all_rescued(pm, &state.nodes, &ledger.rescued_panels);
                    let hidden_or_collapsed = pm.visibility
                        == ElementVisibility::StructuralDisclosureHidden
                        || pm.nearest_hidden_ancestor.is_some()
                        || pm.panel_style == PanelStyle::Collapsed
                        || (pm.panel_style == PanelStyle::Clipped && reserved.contains(pid))
                        || (!doc_has_landmark && !pm.heading_or_landmark);
                    !pm.ancestor_hard_excluded
                        && pm.visibility != ElementVisibility::HardExcluded
                        && chain_ok
                        && pm.structural_text_bytes >= 1
                        && hidden_or_collapsed
                });

                if all_eligible {
                    if reveal && ledger.hidden_count + panel_ids.len() <= MAX_EXPANDED_PANELS {
                        let lvl = (disc.heading_level + 1).clamp(2, 6);
                        for (idx, &pid) in panel_ids.iter().enumerate() {
                            ledger.hidden_count += 1;
                            ledger.claimed_panels.insert(pid);
                            let panel_label = if idx == 0 {
                                label.clone()
                            } else {
                                format!("{label} ({})", idx + 1)
                            };
                            ledger.rescued_panels.insert(
                                pid,
                                RescuedPanelMeta {
                                    kind: RescuedPanelKind::Disclosure,
                                    label: panel_label,
                                    was_hidden: true,
                                    heading_level: lvl,
                                    inner_heading_shift: 0,
                                },
                            );
                        }
                        group
                            .items
                            .push(PendingGateItem::Expanded { panel_ids, label });
                    } else {
                        if reveal {
                            group.capped = true;
                        }
                        ledger.named_panels.extend(&panel_ids);
                        group.items.push(PendingGateItem::InDom { label });
                    }
                } else if label.chars().filter(|c| c.is_alphabetic()).count() >= 3 {
                    group.items.push(PendingGateItem::Unmounted { label });
                } else {
                    unresolved |= reveal;
                }
            }
            _ => {
                if label.chars().filter(|c| c.is_alphabetic()).count() >= 3 {
                    group.items.push(PendingGateItem::Unmounted { label });
                } else {
                    unresolved |= reveal;
                }
            }
        }
    }
    if let Some(g) = pending_disclosures.take() {
        if !g.items.is_empty() {
            gates.push(g);
        }
    }
    (gates, unresolved)
}

impl DisclosurePlan {
    // Inspect the uncapped plan, including controls beyond the public descriptor limit.
    // No matching controls means there is nothing for a browser to activate.
    pub(super) fn satisfies(&self, reveal: RevealPolicy, survivors: &HashSet<NodeId>) -> bool {
        if self.unresolved_trigger {
            return false;
        }
        for gate in &self.pending_gates {
            if !((gate.kind == UiGateKind::Tablist && reveal.reveals_tabs())
                || (gate.kind == UiGateKind::Disclosure && reveal.reveals_disclosures()))
            {
                continue;
            }
            for item in &gate.items {
                match item {
                    PendingGateItem::Expanded { panel_ids, .. }
                        if panel_ids.iter().all(|id| survivors.contains(id)) => {}
                    // Browser escalation cannot lift the static panel cap.
                    PendingGateItem::InDom { .. } if gate.capped => {}
                    _ => return false,
                }
            }
        }
        true
    }
}

pub(crate) fn finalize_ui_gates(
    pending_gates: &[PendingUiGate],
    surviving_rescued: &HashSet<NodeId>,
) -> Vec<UiGateDescriptor> {
    let mut out = Vec::new();
    let mut occurrences: HashMap<(UiGateKind, Option<&str>), usize> = HashMap::new();

    for gate in pending_gates {
        if out.len() >= MAX_UI_GATES {
            break;
        }
        let mut in_dom_labels: Vec<String> = Vec::new();
        let mut unmounted_labels: Vec<String> = Vec::new();
        let mut in_dom_count = 0usize;
        let mut unmounted_count = 0usize;

        for item in &gate.items {
            match item {
                PendingGateItem::Expanded { panel_ids, label } => {
                    let all_survived = panel_ids.iter().all(|id| surviving_rescued.contains(id));
                    if !all_survived {
                        unmounted_count += 1;
                        if unmounted_labels.len() < MAX_UI_GATE_LABELS {
                            unmounted_labels.push(label.clone());
                        }
                    }
                }
                PendingGateItem::InDom { label } => {
                    in_dom_count += 1;
                    if in_dom_labels.len() < MAX_UI_GATE_LABELS {
                        in_dom_labels.push(label.clone());
                    }
                }
                PendingGateItem::Unmounted { label } => {
                    unmounted_count += 1;
                    if unmounted_labels.len() < MAX_UI_GATE_LABELS {
                        unmounted_labels.push(label.clone());
                    }
                }
                PendingGateItem::Opaque { label } => {
                    unmounted_count += 1;
                    if let Some(l) = label {
                        if unmounted_labels.len() < MAX_UI_GATE_LABELS {
                            unmounted_labels.push(l.clone());
                        }
                    }
                }
            }
        }

        let gated_count = in_dom_count + unmounted_count;
        if gated_count == 0 {
            continue;
        }

        let presence = if gate.opaque_only {
            UiGatePresence::Opaque
        } else if in_dom_count > 0 && unmounted_count > 0 {
            UiGatePresence::Mixed
        } else if in_dom_count > 0 {
            UiGatePresence::InDom
        } else {
            UiGatePresence::Unmounted
        };

        let occ_entry = occurrences
            .entry((gate.kind, gate.section_heading.as_deref()))
            .or_insert(0);
        let occ_idx = *occ_entry;
        *occ_entry += 1;

        let identifier = ui_gate_identifier(
            gate.kind,
            presence,
            gate.section_heading.as_deref(),
            gate.active_label.as_deref(),
            &in_dom_labels,
            &unmounted_labels,
            gate.capped,
            occ_idx,
        );

        out.push(UiGateDescriptor {
            identifier,
            kind: gate.kind,
            presence,
            section_heading: gate.section_heading.clone(),
            in_dom_labels,
            unmounted_labels,
            gated_count,
            capped: gate.capped,
            active_label: gate.active_label.clone(),
            untrusted_content: true,
        });
    }

    out
}

/// Remove revealed tab/disclosure labels from indexed `ui_gates`, drop resolved gates,
/// and propagate `reveal_capped` onto remaining gates of the same kind.
pub fn reconcile_revealed_gates(
    ui_gates: &mut Vec<UiGateDescriptor>,
    revealed: &[(UiGateKind, String)],
    reveal_capped: bool,
) {
    if revealed.is_empty() && !reveal_capped {
        return;
    }
    let normalized_revealed: Vec<(UiGateKind, String)> = revealed
        .iter()
        .filter_map(|(kind, label)| {
            let norm = sanitize_cue_label(label)?.to_ascii_lowercase();
            Some((*kind, norm))
        })
        .collect();

    let mut occurrences: HashMap<(UiGateKind, Option<String>), usize> = HashMap::new();
    let mut updated = Vec::with_capacity(ui_gates.len());

    for mut gate in ui_gates.drain(..) {
        if reveal_capped && matches!(gate.kind, UiGateKind::Tablist | UiGateKind::Disclosure) {
            gate.capped = true;
        }
        let is_revealed = |label: &str| -> bool {
            let Some(clean) = sanitize_cue_label(label) else {
                return false;
            };
            let needle = clean.to_ascii_lowercase();
            normalized_revealed
                .iter()
                .any(|(k, l)| *k == gate.kind && l == &needle)
        };

        let before_total = gate.in_dom_labels.len() + gate.unmounted_labels.len();
        gate.in_dom_labels.retain(|l| !is_revealed(l));
        gate.unmounted_labels.retain(|l| !is_revealed(l));
        let after_total = gate.in_dom_labels.len() + gate.unmounted_labels.len();
        let removed = before_total.saturating_sub(after_total);
        gate.gated_count = gate.gated_count.saturating_sub(removed);

        if gate.gated_count == 0 {
            continue;
        }

        let has_in_dom = !gate.in_dom_labels.is_empty();
        let has_unmounted = !gate.unmounted_labels.is_empty();
        gate.presence = match (gate.presence, has_in_dom, has_unmounted) {
            (UiGatePresence::Opaque, _, _) => UiGatePresence::Opaque,
            (_, true, true) => UiGatePresence::Mixed,
            (_, true, false) => UiGatePresence::InDom,
            (_, false, _) => UiGatePresence::Unmounted,
        };

        let occ_entry = occurrences
            .entry((gate.kind, gate.section_heading.clone()))
            .or_insert(0);
        let occ_idx = *occ_entry;
        *occ_entry += 1;
        gate.identifier = ui_gate_identifier(
            gate.kind,
            gate.presence,
            gate.section_heading.as_deref(),
            gate.active_label.as_deref(),
            &gate.in_dom_labels,
            &gate.unmounted_labels,
            gate.capped,
            occ_idx,
        );
        updated.push(gate);
    }

    *ui_gates = updated;
}

fn hidden_ancestors_all_rescued(
    meta: &NodeAnalysis,
    nodes: &HashMap<NodeId, NodeAnalysis>,
    rescued_panels: &HashMap<NodeId, RescuedPanelMeta>,
) -> bool {
    let mut cur = meta.nearest_hidden_ancestor;
    while let Some(anc) = cur {
        if !rescued_panels.contains_key(&anc) {
            return false;
        }
        cur = nodes.get(&anc).and_then(|m| m.nearest_hidden_ancestor);
    }
    true
}

fn analyze_tree<'a>(root: NodeRef<'a>, root_ctx: WalkContext, state: &mut AnalyzerState<'a>) {
    struct AccFrame {
        heading_or_landmark: bool,
        has_table: bool,
        metrics: NodeMetrics,
        vis_bytes: usize,
        struct_bytes: usize,
        closed_bytes: usize,
        propagate_metrics: bool,
    }

    struct ExitElement {
        panel_style: PanelStyle,
        node_id: NodeId,
        acc_idx: usize,
        parent_acc_idx: usize,
        enter: u32,
        visibility: ElementVisibility,
        has_bp_attr: bool,
        in_boilerplate_ancestor: bool,
        enclosing_landmark: Option<NodeId>,
        nearest_tablist: Option<NodeId>,
        ancestor_hard_excluded: bool,
        nearest_hidden_ancestor: Option<NodeId>,
        child_in_visible: bool,
        saved_heading_state: Option<(u8, Option<String>)>,
    }

    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            ctx: WalkContext,
            parent_acc_idx: usize,
        },
        Exit(ExitElement),
    }

    let mut accs = vec![AccFrame {
        heading_or_landmark: false,
        has_table: false,
        metrics: NodeMetrics::default(),
        vis_bytes: 0,
        struct_bytes: 0,
        closed_bytes: 0,
        propagate_metrics: true,
    }];
    let mut stack: Vec<Step<'a>> = vec![Step::Enter {
        node: root,
        ctx: root_ctx,
        parent_acc_idx: 0,
    }];

    while let Some(step) = stack.pop() {
        match step {
            Step::Exit(frame) => {
                let acc = accs.pop().expect("balanced analyze_tree accumulator");
                debug_assert_eq!(accs.len(), frame.acc_idx);

                if let Some((prev_lvl, prev_heading)) = frame.saved_heading_state {
                    state.current_heading_level = prev_lvl;
                    state.current_section_heading = prev_heading;
                }

                let exit = state.seq;
                state.seq += 1;

                if frame.child_in_visible && state.collect_baseline_metrics {
                    state.baseline_metrics.insert(frame.node_id, acc.metrics);
                }

                state.nodes.insert(
                    frame.node_id,
                    NodeAnalysis {
                        enter: frame.enter,
                        panel_style: frame.panel_style,
                        heading_or_landmark: acc.heading_or_landmark,
                        has_table: acc.has_table,
                        exit,
                        visibility: frame.visibility,
                        has_boilerplate_attr: frame.has_bp_attr,
                        in_boilerplate_ancestor: frame.in_boilerplate_ancestor,
                        enclosing_landmark: frame.enclosing_landmark,
                        nearest_tablist: frame.nearest_tablist,
                        ancestor_hard_excluded: frame.ancestor_hard_excluded,
                        nearest_hidden_ancestor: frame.nearest_hidden_ancestor,
                        visible_text_bytes: acc.vis_bytes,
                        structural_text_bytes: acc.struct_bytes,
                        closed_text_bytes: acc.closed_bytes,
                    },
                );

                let parent = &mut accs[frame.parent_acc_idx];
                if parent.propagate_metrics {
                    parent.metrics.accumulate(acc.metrics);
                }
                parent.heading_or_landmark |= acc.heading_or_landmark;
                parent.has_table |= acc.has_table;
                parent.vis_bytes += acc.vis_bytes;
                parent.struct_bytes += acc.struct_bytes;
                parent.closed_bytes += acc.closed_bytes;
            }
            Step::Enter {
                node,
                ctx,
                parent_acc_idx,
            } => match node.value() {
                Node::Text(text) => {
                    let bytes: usize = text.split_whitespace().map(str::len).sum();
                    let m = if ctx.in_visible_subtree {
                        NodeMetrics::from_text(text, bytes, ctx.in_code, ctx.in_link)
                    } else {
                        NodeMetrics::default()
                    };
                    let vis_bytes = if ctx.in_visible_subtree { bytes } else { 0 };
                    let struct_bytes = if ctx.in_structural_subtree { bytes } else { 0 };
                    let closed_bytes = if ctx.in_closed_block
                        && ctx.in_structural_subtree
                        && !ctx.in_boilerplate
                    {
                        bytes
                    } else {
                        0
                    };
                    let parent = &mut accs[parent_acc_idx];
                    if parent.propagate_metrics {
                        parent.metrics.accumulate(m);
                    }
                    parent.vis_bytes += vis_bytes;
                    parent.struct_bytes += struct_bytes;
                    parent.closed_bytes += closed_bytes;
                }
                Node::Element(el) => {
                    let tag = el.name();
                    if is_inert_tag(tag) || tag == "svg" {
                        continue;
                    }

                    let enter = state.seq;
                    state.seq += 1;

                    if let Some(id) = el.attr("id").filter(|id| !id.is_empty()) {
                        state
                            .ids
                            .entry(id)
                            .and_modify(|slot| *slot = None)
                            .or_insert(Some(node.id()));
                    }

                    let has_bp_attr = has_boilerplate_pattern_attr(el.attr("id"), el.attr("class"));
                    let role = el.attr("role").map(str::trim);

                    let is_open_modal = (tag == "dialog" && el.attr("open").is_some())
                        || (role.is_some_and(|r| r.eq_ignore_ascii_case("dialog"))
                            && el
                                .attr("aria-modal")
                                .is_some_and(|m| m.trim().eq_ignore_ascii_case("true")));
                    if is_open_modal {
                        state.open_modals.push(ControlCandidate {
                            node_id: node.id(),
                            section_heading: state.current_section_heading.clone(),
                        });
                    }

                    let is_bp_el = matches!(tag, "nav" | "footer" | "aside")
                        || (tag == "header" && !has_h1_descendant(node))
                        || role.is_some_and(|r| {
                            r.eq_ignore_ascii_case("navigation")
                                || r.eq_ignore_ascii_case("search")
                                || r.eq_ignore_ascii_case("banner")
                                || r.eq_ignore_ascii_case("contentinfo")
                                || r.eq_ignore_ascii_case("complementary")
                                || r.eq_ignore_ascii_case("menu")
                                || r.eq_ignore_ascii_case("menubar")
                                || r.eq_ignore_ascii_case("dialog")
                                || r.eq_ignore_ascii_case("tooltip")
                        })
                        || has_bp_attr;

                    let is_landmark = is_landmark_element(el);
                    let visibility = if el.attr("inert").is_some()
                        && (ctx.enclosing_landmark.is_none()
                            || is_landmark
                            || is_bp_el
                            || ctx.in_boilerplate
                            || tag == "dialog")
                    {
                        ElementVisibility::HardExcluded
                    } else {
                        match classify_element_visibility(el) {
                            // A panel closed by the page's stylesheet is closed
                            // just as one closed by an attribute is.
                            ElementVisibility::Visible
                                if state.stylesheet.structurally_hides(el) =>
                            {
                                ElementVisibility::StructuralDisclosureHidden
                            }
                            visibility => visibility,
                        }
                    };
                    let saved_heading_state = if is_landmark {
                        let prev = (
                            state.current_heading_level,
                            state.current_section_heading.clone(),
                        );
                        state.current_heading_level = 2;
                        state.current_section_heading = None;
                        Some(prev)
                    } else {
                        None
                    };
                    let enclosing_landmark = if is_landmark {
                        Some(node.id())
                    } else {
                        ctx.enclosing_landmark
                    };
                    let enclosing_section = if is_landmark || tag == "section" {
                        Some(node.id())
                    } else {
                        ctx.enclosing_section
                    };

                    let is_tablist = role.is_some_and(|r| r.eq_ignore_ascii_case("tablist"))
                        || (matches!(tag, "ul" | "ol" | "div") && has_bootstrap_tablist_class(el));
                    let nearest_tablist = if is_tablist {
                        Some(node.id())
                    } else {
                        ctx.nearest_tablist
                    };

                    let ancestor_hard_excluded = ctx.ancestor_hard_excluded;
                    let nearest_hidden_ancestor = ctx.nearest_hidden_ancestor;
                    let in_boilerplate_ancestor = ctx.in_boilerplate;

                    let child_in_visible =
                        ctx.in_visible_subtree && visibility == ElementVisibility::Visible;
                    let child_in_structural =
                        ctx.in_structural_subtree && visibility != ElementVisibility::HardExcluded;

                    if child_in_visible
                        && !in_boilerplate_ancestor
                        && !is_bp_el
                        && is_heading_tag(tag)
                    {
                        if let Some(h_lvl) = tag.as_bytes().get(1).and_then(|b| b.checked_sub(b'0'))
                        {
                            state.current_heading_level = h_lvl;
                        }
                        if let Some(h_txt) = extract_bounded_visible_text_with_stylesheet(
                            node,
                            MAX_UI_GATE_HEADING_BYTES,
                            state.stylesheet,
                        ) {
                            state.current_section_heading = Some(h_txt);
                        }
                    }

                    if role.is_some_and(|r| r.eq_ignore_ascii_case("tabpanel"))
                        || has_class_token(el, "tab-pane")
                    {
                        state.tabpanels.insert(node.id());
                        if let Some(labelled) = el.attr("aria-labelledby") {
                            for tok in labelled.split_whitespace() {
                                state
                                    .aria_labelledby_panels
                                    .entry(tok)
                                    .or_default()
                                    .push(node.id());
                            }
                        }
                    }

                    let is_disabled = el.attr("disabled").is_some()
                        || el
                            .attr("aria-disabled")
                            .is_some_and(|d| d.trim().eq_ignore_ascii_case("true"));

                    let is_aria_tab = role.is_some_and(|r| r.eq_ignore_ascii_case("tab"));
                    let is_bs_tab = !is_aria_tab && is_bootstrap_tab_trigger(el);
                    if (is_aria_tab || is_bs_tab) && !is_disabled {
                        let aria_selected = el
                            .attr("aria-selected")
                            .and_then(|v| {
                                let t = v.trim();
                                if t.eq_ignore_ascii_case("true") {
                                    Some(true)
                                } else if t.eq_ignore_ascii_case("false") {
                                    Some(false)
                                } else {
                                    None
                                }
                            })
                            .or_else(|| {
                                if !is_bs_tab {
                                    return None;
                                }
                                let self_active = has_class_token(el, "active");
                                let li_active = node.parent().is_some_and(|p| {
                                    matches!(p.value(), Node::Element(pe) if pe.name() == "li" && has_class_token(pe, "active"))
                                });
                                Some(self_active || li_active)
                            });
                        let group_key = if let Some(tl) = ctx.nearest_tablist {
                            TabGroupKey::Tablist(tl)
                        } else {
                            let pid = node.parent().map(|p| p.id()).unwrap_or(node.id());
                            *state.parent_tab_counts.entry(pid).or_insert(0) += 1;
                            TabGroupKey::Parent(pid)
                        };
                        state.tabs.push(TabCandidate {
                            node_id: node.id(),
                            group_key,
                            heading_level: state.current_heading_level,
                            section_heading: state.current_section_heading.clone(),
                            aria_selected,
                        });
                    }

                    if !ctx.in_form && enclosing_landmark.is_some() && el.attr("form").is_none() {
                        if tag == "label" {
                            if let Some(id) = el.attr("for") {
                                if !ctx.in_boilerplate
                                    && !ancestor_hard_excluded
                                    && nearest_hidden_ancestor.is_none()
                                    && visibility == ElementVisibility::Visible
                                {
                                    state.labels.insert(id, node.id());
                                }
                            }
                        }
                        let toggle = tag == "input"
                            && el.attr("type") == Some("checkbox")
                            && el.attr("id").is_some_and(|id| {
                                id.split(['-', '_']).any(|t| {
                                    matches!(t, "billing" | "pricing" | "toggle" | "switch")
                                })
                            });
                        // Only outer radios own a label walk, so their subtrees are disjoint.
                        let radio = !ctx.in_radio
                            && role == Some("radio")
                            && el.attr("aria-checked") != Some("true");
                        if !is_disabled && (role == Some("switch") || toggle || radio) {
                            state.switches.push(ControlCandidate {
                                node_id: node.id(),
                                section_heading: state.current_section_heading.clone(),
                            });
                        }
                    }
                    let is_button_ctrl =
                        tag == "button" || role.is_some_and(|r| r.eq_ignore_ascii_case("button"));
                    if is_button_ctrl && !is_disabled {
                        if tag == "button"
                            && role.is_none()
                            && !ctx.in_content_form
                            && [
                                "aria-expanded",
                                "aria-controls",
                                "aria-haspopup",
                                "aria-pressed",
                            ]
                            .iter()
                            .all(|name| el.attr(name).is_none())
                            && el
                                .attr("type")
                                .is_none_or(|t| t.trim().eq_ignore_ascii_case("button"))
                        {
                            state.disclosure_buttons.push(DisclosureCandidate {
                                node_id: node.id(),
                                heading_level: state.current_heading_level,
                                section_heading: state.current_section_heading.clone(),
                                implicit: true,
                            });
                        } else if el
                            .attr("aria-expanded")
                            .is_some_and(|v| v.trim().eq_ignore_ascii_case("false"))
                            && el.attr("aria-haspopup").is_none()
                            && !role.is_some_and(|r| {
                                matches!(
                                    r.to_ascii_lowercase().as_str(),
                                    "tab"
                                        | "combobox"
                                        | "listbox"
                                        | "menuitem"
                                        | "menuitemcheckbox"
                                        | "menuitemradio"
                                        | "option"
                                        | "switch"
                                        | "spinbutton"
                                        | "slider"
                                )
                            })
                        {
                            state.disclosure_buttons.push(DisclosureCandidate {
                                node_id: node.id(),
                                heading_level: state.current_heading_level,
                                section_heading: state.current_section_heading.clone(),
                                implicit: false,
                            });
                        }
                        let is_submit = ctx.in_form
                            && tag == "button"
                            && el
                                .attr("type")
                                .is_none_or(|t| t.trim().eq_ignore_ascii_case("submit"));
                        if !is_submit {
                            state.pagination_buttons.push(ControlCandidate {
                                node_id: node.id(),
                                section_heading: state.current_section_heading.clone(),
                            });
                        }
                    }

                    if tag == "canvas" {
                        state.canvases.push(CanvasCandidate {
                            node_id: node.id(),
                            section_heading: state.current_section_heading.clone(),
                            enclosing_section: ctx.enclosing_section,
                        });
                    }

                    let is_nav_control = matches!(tag, "a" | "button");
                    let entering_link = child_in_visible && is_nav_control && !ctx.in_link;
                    let child_hidden_ancestor =
                        if visibility == ElementVisibility::StructuralDisclosureHidden {
                            Some(node.id())
                        } else {
                            nearest_hidden_ancestor
                        };
                    let child_ctx = WalkContext {
                        enclosing_landmark,
                        enclosing_section,
                        nearest_tablist,
                        nearest_hidden_ancestor: child_hidden_ancestor,
                        in_boilerplate: ctx.in_boilerplate || is_bp_el,
                        in_form: ctx.in_form || tag == "form",
                        in_content_form: (ctx.in_content_form && !is_landmark) || tag == "form",
                        in_radio: ctx.in_radio || role == Some("radio"),
                        ancestor_hard_excluded: ctx.ancestor_hard_excluded
                            || visibility == ElementVisibility::HardExcluded,
                        in_link: ctx.in_link || is_nav_control,
                        in_code: ctx.in_code || matches!(tag, "pre" | "code"),
                        in_visible_subtree: child_in_visible,
                        in_structural_subtree: child_in_structural,
                        in_closed_block: ctx.in_closed_block
                            || (visibility == ElementVisibility::StructuralDisclosureHidden
                                && is_closed_block(el, state.stylesheet)),
                    };

                    let init_metrics = if child_in_visible {
                        NodeMetrics::from_element(el, entering_link)
                    } else {
                        NodeMetrics::default()
                    };
                    let acc_idx = accs.len();
                    accs.push(AccFrame {
                        heading_or_landmark: is_heading_tag(tag) || is_landmark_element(el),
                        has_table: tag == "table",
                        metrics: init_metrics,
                        vis_bytes: 0,
                        struct_bytes: 0,
                        closed_bytes: 0,
                        propagate_metrics: child_in_visible,
                    });
                    stack.push(Step::Exit(ExitElement {
                        panel_style: super::dom::panel_style(el),
                        node_id: node.id(),
                        acc_idx,
                        parent_acc_idx,
                        enter,
                        visibility,
                        has_bp_attr,
                        in_boilerplate_ancestor,
                        enclosing_landmark,
                        nearest_tablist,
                        ancestor_hard_excluded,
                        nearest_hidden_ancestor,
                        child_in_visible,
                        saved_heading_state,
                    }));
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            ctx: child_ctx,
                            parent_acc_idx: acc_idx,
                        });
                    }
                }
                _ => {
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            ctx,
                            parent_acc_idx,
                        });
                    }
                }
            },
        }
    }
}

fn node_inside(
    node_meta: &NodeAnalysis,
    root_id: NodeId,
    nodes: &HashMap<NodeId, NodeAnalysis>,
) -> bool {
    let Some(root_meta) = nodes.get(&root_id) else {
        return false;
    };
    node_meta.enter >= root_meta.enter && node_meta.exit <= root_meta.exit
}

fn billing_cue(text: &str) -> bool {
    text.contains(['$', '€', '£'])
        || text.split(|c: char| !c.is_alphanumeric()).any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "bill"
                    | "billing"
                    | "plan"
                    | "plans"
                    | "price"
                    | "pricing"
                    | "tier"
                    | "subscription"
            )
        })
}

fn is_visible_in_landmark_control(
    meta: &NodeAnalysis,
    baseline_root_id: NodeId,
    doc_has_landmark: bool,
    nodes: &HashMap<NodeId, NodeAnalysis>,
) -> bool {
    node_inside(meta, baseline_root_id, nodes)
        && !meta.in_boilerplate_ancestor
        && !meta.has_boilerplate_attr
        && !meta.ancestor_hard_excluded
        && meta.nearest_hidden_ancestor.is_none()
        && meta.visibility == ElementVisibility::Visible
        && (!doc_has_landmark || meta.enclosing_landmark.is_some())
}

fn resolve_tab_panel(
    doc: &Html,
    tab_id: NodeId,
    baseline_root_id: NodeId,
    doc_has_landmark: bool,
    state: &AnalyzerState<'_>,
    claimed_panels: &HashSet<NodeId>,
) -> Option<NodeId> {
    let tab_node = doc.tree.get(tab_id)?;
    let tab_el = tab_node.value().as_element()?;
    let tab_meta = state.nodes.get(&tab_id)?;

    let has_aria_controls = tab_el
        .attr("aria-controls")
        .is_some_and(|s| !s.trim().is_empty());
    let forward_target: Option<NodeId> = if let Some(raw_ctrls) = tab_el.attr("aria-controls") {
        let mut toks = raw_ctrls.split_whitespace();
        let first = toks.next()?;
        if toks.next().is_some() {
            return None;
        }
        Some(state.unique_id(first)?)
    } else if let Some(fragment_id) = bootstrap_tab_target_id(tab_el) {
        Some(state.unique_id(fragment_id)?)
    } else {
        None
    };

    let reverse_target: Option<NodeId> = tab_el
        .attr("id")
        .filter(|s| !s.is_empty())
        .and_then(|cid| state.unique_id(cid).map(|_| cid))
        .and_then(|cid| state.aria_labelledby_panels.get(cid))
        .filter(|list| list.len() == 1)
        .map(|list| list[0]);

    let candidate_id = if let Some(pid) = forward_target {
        if let Some(p_el) = doc.tree.get(pid).and_then(|n| n.value().as_element()) {
            if let Some(labelled) = p_el
                .attr("aria-labelledby")
                .filter(|s| !s.trim().is_empty())
            {
                let cid = tab_el.attr("id").filter(|s| !s.is_empty())?;
                if !labelled.split_whitespace().any(|t| t == cid) {
                    return None;
                }
            }
        }
        pid
    } else {
        reverse_target.filter(|_| !has_aria_controls)?
    };

    if claimed_panels.contains(&candidate_id) || !state.tabpanels.contains(&candidate_id) {
        return None;
    }

    let p_meta = state.nodes.get(&candidate_id)?;
    if !node_inside(p_meta, baseline_root_id, &state.nodes)
        || p_meta.in_boilerplate_ancestor
        || p_meta.has_boilerplate_attr
    {
        return None;
    }
    if doc_has_landmark && p_meta.enclosing_landmark != tab_meta.enclosing_landmark {
        return None;
    }
    if p_meta.nearest_tablist.is_some() && p_meta.nearest_tablist != tab_meta.nearest_tablist {
        return None;
    }
    Some(candidate_id)
}

/// A button, or a bare wrapper that holds nothing but one.
fn is_lone_button(node: NodeRef<'_>) -> bool {
    let Some(el) = node.value().as_element() else {
        return false;
    };
    if el.name() == "button" {
        return true;
    }
    if !matches!(el.name(), "div" | "span") || el.attr("role").is_some() {
        return false;
    }
    let mut buttons = 0usize;
    node.children().all(|child| match child.value() {
        Node::Text(text) => text.trim().is_empty(),
        Node::Element(child) => {
            buttons += 1;
            child.name() == "button"
        }
        _ => true,
    }) && buttons == 1
}

/// Which way a flat run of sibling buttons and closed blocks pairs up.
/// `Some(true)`: the run opens with a button and ends with a block, so each
/// button owns the block after it. `Some(false)`: the reverse. `None`: the
/// run does not say, as with a single block between two buttons.
///
/// Caches the computed direction for every element in the run inside `scope.flat_run_dirs`
/// so long alternating runs scan in `O(n)` instead of `O(n²)`.
fn flat_run_pairs_forward(
    anchor: NodeRef<'_>,
    scope: &DisclosureScope<'_, '_>,
    closed: impl Fn(&NodeRef<'_>) -> bool,
) -> Option<bool> {
    if let Some(&cached) = scope.flat_run_dirs.borrow().get(&anchor.id()) {
        return cached;
    }
    let mut run_ids = vec![anchor.id()];
    // true = button, false = closed block; a run alternates between them.
    let mut end_of_run = |siblings: &mut dyn Iterator<Item = NodeRef<'_>>| {
        let mut end = true;
        for sibling in siblings.filter(|n| n.value().is_element()) {
            let kind = if closed(&sibling) {
                false
            } else if is_lone_button(sibling) {
                true
            } else {
                break;
            };
            if kind == end {
                break;
            }
            if kind {
                run_ids.push(sibling.id());
            }
            end = kind;
        }
        end
    };
    let first = end_of_run(&mut anchor.prev_siblings());
    let last = end_of_run(&mut anchor.next_siblings());
    let dir = match (first, last) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    };
    let mut cache = scope.flat_run_dirs.borrow_mut();
    for id in run_ids {
        cache.insert(id, dir);
    }
    dir
}

/// Sibling panels a disclosure button with no `aria-controls` may own. An
/// `implicit` button carries no ARIA state, so only a closed block directly
/// after it counts.
fn disclosure_neighbors(
    ctrl_node: NodeRef<'_>,
    scope: &DisclosureScope<'_, '_>,
    implicit: bool,
) -> Option<Vec<NodeId>> {
    let state = scope.state;
    // Ignore one presentational wrapper whose only content is the button.
    let parent = ctrl_node.parent()?;
    let el = parent.value().as_element()?;
    let anchor = if matches!(el.name(), "div" | "span")
        && el.attr("role").is_none()
        && parent
            .children()
            .all(|n| n == ctrl_node || matches!(n.value(), Node::Text(t) if t.trim().is_empty()))
    {
        parent
    } else {
        ctrl_node
    };
    let wrapper = anchor.parent()?.value().as_element()?;
    let content_root = matches!(wrapper.name(), "main" | "article");
    if ctrl_node.value().as_element()?.name() != "button"
        || (!content_root
            && (!matches!(wrapper.name(), "div" | "section" | "li" | "span")
                || is_landmark_element(wrapper)))
    {
        return None;
    }
    let closed = |node: &NodeRef<'_>| {
        node.value()
            .as_element()
            .is_some_and(|el| is_closed_block(el, state.stylesheet))
    };
    // Never guess between two plausible adjacent panels. A flat run of
    // button, panel, button, panel pairs one way only, so there a closed
    // block that belongs to the neighbouring button is not a candidate.
    let pairs_forward = flat_run_pairs_forward(anchor, scope, closed);
    let siblings = [
        anchor
            .prev_siblings()
            .find(|n| n.value().is_element())
            .filter(|panel| !implicit && !(closed(panel) && pairs_forward == Some(true))),
        anchor
            .next_siblings()
            .find(|n| n.value().is_element())
            .filter(|panel| {
                if implicit {
                    pairs_forward == Some(true)
                } else {
                    !(closed(panel) && pairs_forward == Some(false))
                }
            }),
    ];
    Some(
        siblings
            .into_iter()
            .flatten()
            .filter(|s| {
                let Some(el) = s.value().as_element() else {
                    return false;
                };
                let Some(meta) = state.nodes.get(&s.id()) else {
                    return false;
                };
                if el.attr("id").is_some_and(|id| id.starts_with("S:"))
                    || el
                        .attr("role")
                        .is_some_and(|r| r.eq_ignore_ascii_case("tabpanel"))
                {
                    return false;
                }
                // Closed outright by CSS, a class or `hidden`: enough text to be a panel.
                let closed_panel = closed(s)
                    && !content_root
                    && meta.structural_text_bytes >= 32
                    && meta.visibility != ElementVisibility::HardExcluded;
                if implicit {
                    closed_panel
                } else if el.attr("hidden").is_some() || el.attr("inert").is_some() {
                    !content_root && meta.structural_text_bytes >= 32
                } else {
                    closed_panel
                        || (meta.panel_style == PanelStyle::Collapsed
                            && meta.structural_text_bytes > 0
                            && !(el.name() == "section" && meta.heading_or_landmark))
                }
            })
            .map(|s| s.id())
            .collect(),
    )
}

fn resolve_disclosure_targets(
    ctrl_node: NodeRef<'_>,
    ctrl_meta: &NodeAnalysis,
    scope: &DisclosureScope<'_, '_>,
    claimed_panels: &HashSet<NodeId>,
    reserved: &HashSet<NodeId>,
    implicit: bool,
) -> Option<Vec<NodeId>> {
    let DisclosureScope {
        state,
        baseline_root_id,
        doc_has_landmark,
        ..
    } = scope;
    let (baseline_root_id, doc_has_landmark) = (*baseline_root_id, *doc_has_landmark);
    let ctrl_el = ctrl_node.value().as_element()?;
    let candidates = if let Some(ids) = ctrl_el.attr("aria-controls") {
        ids.split_whitespace()
            .map(|tok| state.unique_id(tok))
            .collect::<Option<Vec<_>>>()?
    } else {
        let mut possible = disclosure_neighbors(ctrl_node, scope, implicit)?.into_iter();
        let panel = possible.next()?;
        if possible.next().is_some() || reserved.contains(&panel) {
            return None;
        }
        vec![panel]
    };
    if candidates.is_empty() {
        return None;
    }
    let mut targets = Vec::new();
    let mut seen_large = (candidates.len() > 16).then(|| HashSet::with_capacity(candidates.len()));
    for pid in candidates {
        let duplicate = match seen_large.as_mut() {
            Some(set) => !set.insert(pid),
            None => targets.contains(&pid),
        };
        if claimed_panels.contains(&pid) || duplicate {
            return None;
        }
        let p_node = ctrl_node.tree().get(pid)?;
        let p_el = p_node.value().as_element()?;
        if matches!(
            p_el.name(),
            "html" | "body" | "nav" | "header" | "footer" | "aside" | "dialog" | "form"
        ) || is_landmark_element(p_el)
        {
            return None;
        }
        if p_el.attr("role").is_some_and(|r| {
            let t = r.trim();
            t.eq_ignore_ascii_case("menu")
                || t.eq_ignore_ascii_case("menubar")
                || t.eq_ignore_ascii_case("listbox")
                || t.eq_ignore_ascii_case("tooltip")
                || t.eq_ignore_ascii_case("dialog")
                || t.eq_ignore_ascii_case("navigation")
        }) {
            return None;
        }
        let p_meta = state.nodes.get(&pid)?;
        if !node_inside(p_meta, baseline_root_id, &state.nodes)
            || p_meta.in_boilerplate_ancestor
            || p_meta.has_boilerplate_attr
        {
            return None;
        }
        if doc_has_landmark && p_meta.enclosing_landmark != ctrl_meta.enclosing_landmark {
            return None;
        }
        targets.push(pid);
    }

    Some(targets)
}

fn extract_heading_inside(
    node: NodeRef<'_>,
    max_bytes: usize,
    stylesheet: &StaticStylesheet,
) -> Option<String> {
    for desc in node.descendants() {
        if let Some(el) = desc.value().as_element() {
            if is_heading_tag(el.name()) {
                if let Some(txt) =
                    extract_bounded_visible_text_with_stylesheet(desc, max_bytes, stylesheet)
                {
                    return Some(txt);
                }
            }
        }
    }
    None
}

fn has_bootstrap_tablist_class(el: &Element) -> bool {
    has_class_token(el, "nav-tabs") || has_class_token(el, "nav-pills")
}

fn is_bootstrap_tab_trigger(el: &Element) -> bool {
    if !matches!(el.name(), "a" | "button") {
        return false;
    }
    ["data-toggle", "data-bs-toggle"].iter().any(|attr| {
        el.attr(attr).is_some_and(|v| {
            let t = v.trim();
            t.eq_ignore_ascii_case("tab") || t.eq_ignore_ascii_case("pill")
        })
    })
}

fn bootstrap_tab_target_id(el: &Element) -> Option<&str> {
    if !is_bootstrap_tab_trigger(el) {
        return None;
    }
    ["data-bs-target", "data-target", "href"]
        .iter()
        .find_map(|attr| {
            let raw = el.attr(attr)?.trim();
            let id = raw.strip_prefix('#')?.trim();
            (!id.is_empty() && !id.contains(char::is_whitespace)).then_some(id)
        })
}

fn is_pagination_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "load more",
        "show more",
        "view more",
        "more results",
        "show all",
        "next page",
        "load previous",
        "view all",
    ];
    PATTERNS.iter().any(|pat| {
        if let Some(rest) = lower.strip_prefix(pat) {
            rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == '(' || c == ':')
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{extract_document_parsed, ExtractOptions, ExtractionScope};
    use url::Url;

    #[test]
    fn reveal_keeps_real_disclosures_and_tabs_alongside_viewport_mirrors() {
        let url = Url::parse("https://example.org").unwrap();
        for bp in ["sm", "md", "lg", "xl", "2xl"] {
            let html = format!(
                r#"<main>
                <div class="hidden {bp}:grid">Wide layout</div>
                <div class="{bp}:hidden"><h3>Mobile heading</h3></div>
                <button aria-expanded="false" aria-controls="one">Summary</button>
                <div id="one" hidden>First panel</div>
                <button aria-expanded="false" aria-controls="two">Billing</button>
                <div id="two" style="display:none">Second panel</div>
                <button role="tab" aria-controls="rust" aria-selected="false">Rust</button>
                <div id="rust" role="tabpanel" class="hidden">Install cargo</div>
                <p class="md:hidden">Unique content</p></main>"#
            );
            for reveal in [RevealPolicy::Disclosures, RevealPolicy::All] {
                let opts = ExtractOptions {
                    reveal,
                    ..Default::default()
                };
                let md = extract_document_parsed(&html, None, &url, Some("text/html"), &opts)
                    .unwrap()
                    .content;
                for label in [
                    "Wide layout",
                    "First panel",
                    "Second panel",
                    "Unique content",
                ] {
                    assert_eq!(md.matches(label).count(), 1, "{md}");
                }
                assert!(md.contains("Mobile heading"), "{md}");
                assert_eq!(
                    md.contains("Install cargo"),
                    reveal == RevealPolicy::All,
                    "{md}"
                );
            }
        }
    }

    #[test]
    fn lone_paired_tab_expands_and_missing_panel_escalates() {
        let html = "<main>
            <button role=tab aria-controls=rust aria-selected=false>Rust</button>
            <div role=tabpanel id=rust hidden><p>Install cargo</p></div></main>";
        let opts = ExtractOptions {
            reveal: RevealPolicy::Tabs,
            ..Default::default()
        };
        let url = Url::parse("https://example.org").unwrap();
        let doc = extract_document_parsed(html, None, &url, Some("text/html"), &opts).unwrap();
        assert!(doc.content.contains("Install cargo"), "{}", doc.content);
        assert!(crate::extract::ParsedHtml::parse(html).satisfies_reveal(&opts));
        assert!(
            !crate::extract::ParsedHtml::parse(&html.replace("id=rust", "id=other"))
                .satisfies_reveal(&opts)
        );
    }

    #[test]
    fn explicit_false_tab_with_duplicate_id_is_unmounted_while_unattributed_tab_is_ignored() {
        let html = r#"
            <html><body><main>
              <div role="tablist">
                <button role="tab" aria-controls="ok-panel" aria-selected="false">Rust</button>
                <button role="tab" aria-controls="dup" aria-selected="false">DupTab</button>
                <button role="tab" aria-controls="missing">NoAttrTab</button>
              </div>
              <div id="ok-panel" role="tabpanel" hidden><p>Rust body</p></div>
              <div id="dup" role="tabpanel" hidden><p>A</p></div>
              <div id="dup" role="tabpanel" hidden><p>B</p></div>
            </main></body></html>
        "#;
        let url = Url::parse("https://example.com/tabs").unwrap();
        let opts = ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            reveal: RevealPolicy::None,
            ..Default::default()
        };
        let doc = extract_document_parsed(html, None, &url, Some("text/html"), &opts).unwrap();
        assert_eq!(doc.ui_gates.len(), 1);
        let gate = &doc.ui_gates[0];
        assert_eq!(gate.kind, UiGateKind::Tablist);
        assert_eq!(gate.presence, UiGatePresence::Mixed);
        assert_eq!(gate.in_dom_labels, vec!["Rust"]);
        assert_eq!(gate.unmounted_labels, vec!["DupTab"]);
    }
}

#[test]
fn switches_do_not_require_browser_reveal_or_hide_panel_actions() {
    use crate::arguments::Surface;
    use crate::extract::{ExtractOptions, ParsedHtml};
    let html = "<main><h1>Pricing</h1><button role=switch aria-checked=false>Annual pricing</button></main>";
    for reveal in [
        RevealPolicy::Tabs,
        RevealPolicy::Disclosures,
        RevealPolicy::All,
    ] {
        let options = ExtractOptions {
            reveal,
            ..Default::default()
        };
        assert!(ParsedHtml::parse(html).satisfies_reveal(&options));
        let dynamic = html.replace(
            "</main>",
            "<button aria-expanded=false aria-controls=missing>More details</button></main>",
        );
        assert_eq!(
            ParsedHtml::parse(&dynamic).satisfies_reveal(&options),
            reveal == RevealPolicy::Tabs
        );
    }
    let gate = |kind, presence| UiGateDescriptor {
        identifier: "g_test".into(),
        kind,
        presence,
        section_heading: None,
        active_label: None,
        in_dom_labels: vec![],
        unmounted_labels: vec![],
        gated_count: 1,
        capped: false,
        untrusted_content: true,
    };
    let mut capped = gate(UiGateKind::Tablist, UiGatePresence::InDom);
    capped.capped = true;
    let cue = format_ui_gates_cue(
        &[capped, gate(UiGateKind::Switch, UiGatePresence::Opaque)],
        InDomRescue::NetworkReveal,
        Surface::CliFetch,
    )
    .unwrap();
    assert!(
        cue.contains("32-panel cap") && !cue.contains("--reveal"),
        "{cue}"
    );
    for (kind, action) in [
        (UiGateKind::Tablist, "tabs"),
        (UiGateKind::Disclosure, "disclosures"),
    ] {
        let cue = format_ui_gates_cue(
            &[
                gate(UiGateKind::Switch, UiGatePresence::Opaque),
                gate(kind, UiGatePresence::InDom),
            ],
            InDomRescue::NetworkReveal,
            Surface::CliFetch,
        )
        .unwrap();
        assert!(
            cue.contains("switch") && cue.contains(&format!("--reveal {action}")),
            "{cue}"
        );
    }
}

#[test]
fn css_disclosures_require_a_live_unambiguous_neighbor() {
    use crate::extract::{ExtractOptions, ParsedHtml};
    for reveal in [RevealPolicy::Disclosures, RevealPolicy::All] {
        let opts = ExtractOptions {
            reveal,
            ..Default::default()
        };
        let satisfies = |panel: &str| {
            ParsedHtml::parse(&format!(
                "<main><div><button aria-expanded=false>Details</button>{panel}</div></main>"
            ))
            .satisfies_reveal(&opts)
        };
        for attr in [
            "style='height: 0px'",
            "style='max-height: 0'",
            "class='h-0'",
            "class='max-h-0'",
            "style='height:0; overflow:hidden'",
            "class='grid-rows-[0fr]'",
        ] {
            assert!(
                satisfies(&format!("<div {attr}>Monthly pricing</div>")),
                "{attr}"
            );
            assert!(!satisfies(&format!("<div {attr}>  </div>")));
        }
        for panel in [
            "<section class=overflow-hidden><h2>Unrelated news</h2>News</section>",
            "<div style='height:0'><span hidden>later</span></div>",
            "<div hidden class=overflow-hidden>later</div>",
            "<div inert class=overflow-hidden>later</div>",
            "<div style='overflow:hidden'>Visible</div>",
            "<div style='height:0;height:auto;overflow:hidden'>Visible</div>",
        ] {
            assert!(!satisfies(panel), "{panel}");
        }
        assert!(!ParsedHtml::parse("<main><div><div class=h-0></div><button aria-expanded=false>Details</button><section class=overflow-hidden><h2>Unrelated news</h2></section></div></main>").satisfies_reveal(&opts));
        assert!(ParsedHtml::parse("<main><button aria-expanded=false aria-controls=drawer>Details</button><div id=drawer class=overflow-hidden>Pricing details</div></main>").satisfies_reveal(&opts));
        assert!(!satisfies(""));
        assert!(!satisfies("<div style='height:10px'>Visible content</div>"));
        assert!(!satisfies(
            "<div style='height:0;opacity:0'>Cloaked content</div>"
        ));
    }
}

#[test]
fn round10_capped_reveal_marks_source_incomplete_and_refuses_false_certified_absent() {
    use crate::extract::{extract_document, ExtractOptions};
    use url::Url;

    let url = Url::parse("https://docs.example.org/faq").unwrap();
    let build_faq = |count: usize, needle_panel: Option<usize>| {
        let mut html = String::from("<!doctype html><html><body><main><h1>FAQ</h1>");
        for idx in 1..=count {
            let body = if needle_panel == Some(idx) {
                format!("Panel {idx} contains capybara details.")
            } else {
                format!("Panel {idx} routine answer text.")
            };
            html.push_str(&format!(
                "<button aria-expanded=\"false\" aria-controls=\"p{idx}\">Question {idx}</button>\
                 <div id=\"p{idx}\" hidden><p>{body}</p></div>"
            ));
        }
        html.push_str("</main></body></html>");
        html
    };

    // 1. 33 in-landmark disclosures with `capybara` exclusively in panel 33 (beyond MAX_EXPANDED_PANELS=32):
    //    must mark `ui_gates[0].capped`, `source_incomplete`, `complete == false`, `certified_absent == false`.
    let html_33_tail = build_faq(33, Some(33));
    for format in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = extract_document(
            &html_33_tail,
            &url,
            Some("text/html"),
            &ExtractOptions {
                format,
                reveal: RevealPolicy::Disclosures,
                find: Some("capybara".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            doc.ui_gates.first().is_some_and(|g| g.capped),
            "format={format:?} expected ui_gates[0].capped == true: {:?}",
            doc.ui_gates
        );
        assert!(doc.is_source_incomplete(), "format={format:?} {doc:?}");
        let fr = doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 0, "format={format:?} {fr:?}");
        assert!(!fr.complete, "format={format:?} {fr:?}");
        assert!(!fr.certified_absent, "format={format:?} {fr:?}");
    }

    // 2. Moving `capybara` to panel 32 finds 1 match (while still marking source_incomplete for panel 33).
    let html_33_at_32 = build_faq(33, Some(32));
    let found_32 = extract_document(
        &html_33_at_32,
        &url,
        Some("text/html"),
        &ExtractOptions {
            reveal: RevealPolicy::Disclosures,
            find: Some("capybara".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(found_32.find_result.as_ref().unwrap().total_matches, 1);

    // 3. <= 32 panels expands completely with `source_incomplete == false` and exact `complete == true`.
    let html_32_absent = build_faq(32, None);
    let doc_32 = extract_document(
        &html_32_absent,
        &url,
        Some("text/html"),
        &ExtractOptions {
            reveal: RevealPolicy::Disclosures,
            find: Some("capybara".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!doc_32.is_source_incomplete(), "{doc_32:?}");
    let fr_32 = doc_32.find_result.as_ref().unwrap();
    assert!(fr_32.complete, "{fr_32:?}");
    assert!(fr_32.certified_absent, "{fr_32:?}");

    // 4. Even when > MAX_UI_GATES (16) separate disclosure sections exist so the capped gate is
    //    truncated from `ui_gates`, `source_incomplete` is still preserved from the full plan.
    let mut html_many_sections = String::from("<!doctype html><html><body><main><h1>Docs</h1>");
    let mut idx = 0usize;
    for sec in 1..=18 {
        html_many_sections.push_str(&format!("<h2>Section {sec}</h2>"));
        for _ in 0..2 {
            idx += 1;
            let body = if idx == 36 {
                "Hidden capybara beyond gate descriptor cap."
            } else {
                "Standard disclosure answer."
            };
            html_many_sections.push_str(&format!(
                "<button aria-expanded=\"false\" aria-controls=\"s{idx}\">Item {idx}</button>\
                 <div id=\"s{idx}\" hidden><p>{body}</p></div>"
            ));
        }
    }
    html_many_sections.push_str("</main></body></html>");
    let many_doc = extract_document(
        &html_many_sections,
        &url,
        Some("text/html"),
        &ExtractOptions {
            reveal: RevealPolicy::Disclosures,
            find: Some("capybara".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(many_doc.is_source_incomplete(), "{many_doc:?}");
    let many_fr = many_doc.find_result.as_ref().unwrap();
    assert!(
        !many_fr.complete && !many_fr.certified_absent,
        "{many_fr:?}"
    );
}

#[cfg(test)]
fn auto_accordion_page(visible_words: usize, panels: &[(&str, usize)]) -> String {
    let mut html = String::from("<main><h1>Passes</h1><p>");
    html.push_str(&"visible ".repeat(visible_words));
    html.push_str("</p>");
    for (idx, (label, words)) in panels.iter().enumerate() {
        html.push_str(&format!(
            "<button aria-expanded=false aria-controls=p{idx}>{label}</button>\
             <div id=p{idx} hidden><p>{}</p></div>",
            "concealed ".repeat(*words)
        ));
    }
    html.push_str("</main>");
    html
}

#[cfg(test)]
fn extract_default(html: &str) -> crate::extract::ExtractedDocument {
    crate::extract::extract_document_parsed(
        html,
        None,
        &url::Url::parse("https://example.org/passes").unwrap(),
        Some("text/html"),
        &crate::extract::ExtractOptions::default(),
    )
    .unwrap()
}

#[test]
fn auto_reveals_disclosures_only_when_hidden_text_dominates() {
    // 2 x 60 hidden words (1,080 bytes) against 40 visible words: the panels are the page.
    let dominant = extract_default(&auto_accordion_page(
        40,
        &[("Day pass", 60), ("Annual", 60)],
    ));
    assert_eq!(dominant.content.matches("concealed").count(), 120);
    assert!(dominant.content.contains("Disclosure: Day pass"));
    assert!(dominant.ui_gates.is_empty(), "{:?}", dominant.ui_gates);
    assert!(!dominant.is_source_incomplete());

    // The same panels under four times as much visible text stay pruned and cued.
    let minor = extract_default(&auto_accordion_page(
        400,
        &[("Day pass", 60), ("Annual", 60)],
    ));
    assert!(!minor.content.contains("concealed"), "{}", minor.content);
    assert_eq!(minor.ui_gates.len(), 1);
    assert_eq!(minor.ui_gates[0].presence, UiGatePresence::InDom);
    assert_eq!(minor.ui_gates[0].in_dom_labels, ["Day pass", "Annual"]);
}

#[test]
fn auto_reveal_ignores_small_or_explicitly_refused_panels() {
    // 40 hidden words (360 bytes) dominate a near-empty page but stay under the floor.
    let small = auto_accordion_page(2, &[("Details", 40)]);
    assert!(!extract_default(&small).content.contains("concealed"));

    let dominant = auto_accordion_page(40, &[("Day pass", 120)]);
    for (reveal, revealed) in [
        (RevealPolicy::None, false),
        (RevealPolicy::Tabs, false),
        (RevealPolicy::Auto, true),
        (RevealPolicy::Disclosures, true),
    ] {
        let doc = crate::extract::extract_document_parsed(
            &dominant,
            None,
            &url::Url::parse("https://example.org/passes").unwrap(),
            Some("text/html"),
            &crate::extract::ExtractOptions {
                reveal,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(doc.content.contains("concealed"), revealed, "{reveal:?}");
    }
    // HTML output keeps the page's own markup under every policy.
    let html_with = |reveal| {
        crate::extract::extract_document_parsed(
            &dominant,
            None,
            &url::Url::parse("https://example.org/passes").unwrap(),
            Some("text/html"),
            &crate::extract::ExtractOptions {
                format: OutputFormat::Html,
                reveal,
                ..Default::default()
            },
        )
        .unwrap()
        .content
    };
    assert_eq!(html_with(RevealPolicy::Auto), html_with(RevealPolicy::None));
    assert!(!html_with(RevealPolicy::Auto).contains("Disclosure:"));
}

#[test]
fn auto_reveal_counts_nested_panels_once_and_leaves_tabs_alone() {
    // The inner panel's 50 words sit inside the outer panel's 50 + 50. Counted once the
    // hidden text is 900 bytes, below the 1,120 visible bytes; counted twice it would win.
    let nested = format!(
        "<main><h1>Guide</h1><p>{}</p>\
         <button aria-expanded=false aria-controls=outer>Outer</button>\
         <div id=outer hidden><p>{}</p>\
         <button aria-expanded=false aria-controls=inner>Inner</button>\
         <div id=inner hidden><p>{}</p></div></div></main>",
        "visible ".repeat(160),
        "concealed ".repeat(50),
        "concealed ".repeat(50),
    );
    assert!(!extract_default(&nested).content.contains("concealed"));

    let tabs = format!(
        "<main><h1>SDK</h1><div role=tablist>\
         <button role=tab id=t1 aria-selected=true aria-controls=js>JS</button>\
         <button role=tab id=t2 aria-selected=false aria-controls=rs>Rust</button></div>\
         <div role=tabpanel id=js aria-labelledby=t1><p>npm install</p></div>\
         <div role=tabpanel id=rs aria-labelledby=t2 hidden><p>{}</p></div></main>",
        "concealed ".repeat(200),
    );
    let doc = extract_default(&tabs);
    assert!(!doc.content.contains("concealed"), "{}", doc.content);
    assert_eq!(doc.ui_gates[0].kind, UiGateKind::Tablist);
}

#[test]
fn auto_reveal_never_requests_a_browser() {
    use crate::extract::{ExtractOptions, ParsedHtml};
    assert_eq!(RevealPolicy::default(), RevealPolicy::Auto);
    for policy in [RevealPolicy::Auto, RevealPolicy::None] {
        assert!(!policy.is_explicit());
        assert_eq!(policy.browser(), RevealPolicy::None);
    }
    for policy in [
        RevealPolicy::Tabs,
        RevealPolicy::Disclosures,
        RevealPolicy::All,
    ] {
        assert!(policy.is_explicit());
        assert_eq!(policy.browser(), policy);
    }
    assert!(!crate::fetch::FetchOptions::default().has_browser_actions());
    // A control whose panel is not in the DOM would escalate a named request. `auto` does not.
    let unmounted =
        "<main><h1>FAQ</h1><button aria-expanded=false aria-controls=gone>Returns</button></main>";
    let named = ExtractOptions {
        reveal: RevealPolicy::Disclosures,
        ..Default::default()
    };
    assert!(!ParsedHtml::parse(unmounted).satisfies_reveal(&named));
    assert!(ParsedHtml::parse(unmounted).satisfies_reveal(&ExtractOptions::default()));
}

#[cfg(test)]
fn headings(markdown: &str) -> Vec<&str> {
    markdown.lines().filter(|l| l.starts_with('#')).collect()
}

#[cfg(test)]
fn extract_revealing(html: &str, reveal: RevealPolicy) -> String {
    crate::extract::extract_document_parsed(
        html,
        None,
        &url::Url::parse("https://example.org/guide").unwrap(),
        Some("text/html"),
        &crate::extract::ExtractOptions {
            reveal,
            ..Default::default()
        },
    )
    .unwrap()
    .content
}

#[test]
fn revealed_panel_headings_nest_under_the_panel_heading() {
    let body = "Members swim in any lane at any staffed hour of the week. ".repeat(6);
    let page = format!(
        "<main><h1>Pool</h1><h2>Memberships</h2>\
         <h3><button aria-expanded=false aria-controls=adult>Adult</button></h3>\
         <div id=adult hidden><h2>Adult membership</h2><p>{body}</p>\
         <h4>Included</h4><p>{body}</p><h3>Joining</h3><p>{body}</p></div>\
         <h3><button aria-expanded=false aria-controls=lessons>Lessons</button></h3>\
         <div id=lessons hidden><p>{body}</p><h5>Term dates</h5><p>{body}</p><h6>Breaks</h6></div>\
         <h2>Opening hours</h2><p>Open daily.</p></main>"
    );
    let nested = [
        "# Pool",
        "## Memberships",
        "#### Disclosure: Adult",
        // h2, h4 and h3 keep their order of depth below the panel heading.
        "##### Adult membership",
        "###### Included",
        "###### Joining",
        "#### Disclosure: Lessons",
        // Already below the panel heading: unchanged.
        "##### Term dates",
        "###### Breaks",
        "## Opening hours",
    ];
    for reveal in [RevealPolicy::Auto, RevealPolicy::Disclosures] {
        let content = extract_revealing(&page, reveal);
        assert_eq!(headings(&content), nested, "{reveal:?}");
    }
    assert_eq!(
        headings(&extract_revealing(&page, RevealPolicy::None)),
        ["# Pool", "## Memberships", "## Opening hours"]
    );
}

#[test]
fn revealed_tab_headings_nest_and_a_self_titled_visible_panel_keeps_its_levels() {
    let page = "<main><h1>Install</h1><h2>Pick a platform</h2>\
        <div role=tablist>\
        <button role=tab aria-selected=true aria-controls=linux>Linux</button>\
        <button role=tab aria-selected=false aria-controls=mac>macOS</button></div>\
        <div id=linux role=tabpanel><h2>Linux</h2><p>Use the package.</p>\
        <h4>Check</h4><p>Print the version.</p></div>\
        <div id=mac role=tabpanel hidden><h2>Mac builds</h2><p>Use the disk image.</p>\
        <h4>Check</h4><p>Print the version.</p></div></main>";
    let content = extract_revealing(page, RevealPolicy::Tabs);
    assert_eq!(
        headings(&content),
        [
            "# Install",
            "## Pick a platform",
            // The visible panel opens with its own label, so it gets no added
            // heading and nothing to nest under.
            "## Linux",
            "#### Check",
            "### Tab: macOS",
            "#### Mac builds",
            "###### Check",
        ],
        "{content}"
    );
}

#[test]
fn nested_revealed_panels_each_nest_their_own_headings() {
    let body = "Details that only show once the section is opened. ".repeat(4);
    // Both controls are visible; the second panel sits inside the first.
    let page = format!(
        "<main><h1>Guide</h1><h2>Topics</h2>\
         <button aria-expanded=false aria-controls=outer>Outer</button>\
         <button aria-expanded=false aria-controls=inner>Inner</button>\
         <div id=outer hidden><h3>Notes</h3><p>{body}</p>\
         <div id=inner hidden><h2>Deep</h2><p>{body}</p></div></div></main>"
    );
    let content = extract_revealing(&page, RevealPolicy::Disclosures);
    assert_eq!(
        headings(&content),
        [
            "# Guide",
            "## Topics",
            "### Disclosure: Outer",
            "#### Notes",
            "#### Disclosure: Inner",
            "##### Deep",
        ],
        "{content}"
    );
}

#[test]
fn headings_in_a_panel_that_stays_hidden_do_not_deepen_the_revealed_ones() {
    let body = "Details that only show once the section is opened. ".repeat(4);
    // The inner control is itself hidden, so its panel stays pruned.
    let page = format!(
        "<main><h1>Guide</h1><h2>Topics</h2>\
         <button aria-expanded=false aria-controls=outer>Outer</button>\
         <div id=outer hidden><h3>Notes</h3><p>{body}</p>\
         <button aria-expanded=false aria-controls=inner>Inner</button>\
         <div id=inner hidden><h1>Deep</h1><p>{body}</p></div></div></main>"
    );
    let content = extract_revealing(&page, RevealPolicy::Disclosures);
    assert!(!content.contains("Deep"), "{content}");
    assert_eq!(
        headings(&content),
        [
            "# Guide",
            "## Topics",
            "### Disclosure: Outer",
            "#### Notes"
        ],
        "{content}"
    );
}

#[cfg(test)]
fn gate_labels(doc: &crate::extract::ExtractedDocument) -> (Vec<&str>, Vec<&str>) {
    let labels = |pick: fn(&UiGateDescriptor) -> &Vec<String>| {
        doc.ui_gates
            .iter()
            .flat_map(pick)
            .map(String::as_str)
            .collect::<Vec<_>>()
    };
    (
        labels(|gate| &gate.in_dom_labels),
        labels(|gate| &gate.unmounted_labels),
    )
}

#[cfg(test)]
fn styled_page(style: &str, visible_words: usize, body: &str) -> String {
    format!(
        "<html><head><title>Borrowing</title><style>{style}</style></head><body><main>\
         <h1>Borrowing</h1><p>{}</p><div class=wrap>{body}</div></main></body></html>",
        "visible ".repeat(visible_words)
    )
}

#[test]
fn a_plain_button_owns_the_closed_block_right_after_it() {
    for (style, attrs) in [
        (".body { display: none }", "class=body"),
        (".body { visibility: hidden }", "class=body"),
        (".body { max-height: 0; overflow: hidden }", "class=body"),
        (
            ".body { display: none } @media (min-width: 99999px) { .body { display: block } }",
            "class=body",
        ),
        ("", "style='display:none'"),
        ("", "hidden"),
        ("", "class=hidden"),
    ] {
        let folds = format!(
            "<button class=fold>Renew a loan</button>\
             <div {attrs}><p>RENEW-TEXT the renewal steps set out in full for readers.</p></div>\
             <button class=fold type=button>Reserve a title</button>\
             <div {attrs}><p>RESERVE-TEXT the reservation steps set out in full for readers.</p></div>"
        );
        let html = styled_page(style, 200, &folds);

        let doc = extract_default(&html);
        assert!(!doc.content.contains("-TEXT"), "{style} {attrs}");
        assert_eq!(
            gate_labels(&doc),
            (vec!["Renew a loan", "Reserve a title"], vec![]),
            "{style} {attrs}"
        );

        let revealed = extract_revealing(&html, RevealPolicy::Disclosures);
        for expected in [
            "Disclosure: Renew a loan",
            "RENEW-TEXT",
            "Disclosure: Reserve a title",
            "RESERVE-TEXT",
        ] {
            assert!(revealed.contains(expected), "{style} {attrs} {expected}");
        }
        assert!(!extract_revealing(&html, RevealPolicy::None).contains("-TEXT"));

        // Hidden text that outweighs the visible text is revealed by default.
        let dominant = extract_default(&styled_page(style, 5, &folds.repeat(4)));
        assert!(dominant.content.contains("RENEW-TEXT"), "{style} {attrs}");
        assert!(dominant.ui_gates.is_empty(), "{style} {attrs}");
    }
}

#[test]
fn a_plain_button_is_not_a_trigger_without_a_closed_block_after_it() {
    let hidden = "<p>SECRET-TEXT a block that stays out of the output in every mode.</p>";
    for (style, body, kept) in [
        // The block after the button is open.
        (
            "",
            "<button>Print</button><div><p>SHOWN-TEXT opening hours for every branch.</p></div>"
                .to_owned(),
            true,
        ),
        // `aria-hidden` alone does not close a block.
        (
            "",
            format!("<button>Share</button><div aria-hidden=true>{hidden}</div>"),
            false,
        ),
        // The closed block comes before the button, or is not adjacent.
        (
            ".body { display: none }",
            format!("<div class=body>{hidden}</div><button>Close</button>"),
            false,
        ),
        (
            ".body { display: none }",
            format!(
                "<button>Open</button><p>A note between them.</p><div class=body>{hidden}</div>"
            ),
            false,
        ),
        // Too little text to be a panel.
        (
            ".body { display: none }",
            "<button>Open</button><div class=body>SECRET-TEXT</div>".to_owned(),
            false,
        ),
        // Buttons that do something else.
        (
            ".body { display: none }",
            format!("<form><button>Send</button><div class=body>{hidden}</div></form>"),
            false,
        ),
        (
            ".body { display: none }",
            format!("<button type=submit>Send</button><div class=body>{hidden}</div>"),
            false,
        ),
        (
            ".body { display: none }",
            format!("<button aria-pressed=false>Mute</button><div class=body>{hidden}</div>"),
            false,
        ),
        (
            ".body { display: none }",
            format!("<button disabled>Open</button><div class=body>{hidden}</div>"),
            false,
        ),
        // Cloaked rather than closed: never a panel, never revealed.
        (
            ".body { opacity: 0 }",
            format!("<button>Open</button><div class=body>{hidden}</div>"),
            false,
        ),
        (
            ".body { position: absolute; left: -9999px }",
            format!("<button>Open</button><div class=body>{hidden}</div>"),
            false,
        ),
    ] {
        let html = styled_page(style, 60, &body);
        let doc = extract_default(&html);
        assert!(doc.ui_gates.is_empty(), "{body}: {:?}", doc.ui_gates);
        assert_eq!(doc.content.contains("SHOWN-TEXT"), kept, "{body}");
        for reveal in [
            RevealPolicy::Auto,
            RevealPolicy::Disclosures,
            RevealPolicy::All,
        ] {
            let content = extract_revealing(&html, reveal);
            assert!(!content.contains("SECRET-TEXT"), "{body} {reveal:?}");
            assert!(!content.contains("Disclosure:"), "{body} {reveal:?}");
        }
    }
    // A form that wraps the whole page is not the button's form.
    let wrapped = format!(
        "<html><head><style>.body {{ display: none }}</style></head><body><form><main><h1>Borrowing</h1>\
         <p>{}</p><div><button>Renew a loan</button><div class=body>\
         <p>RENEW-TEXT the renewal steps set out in full for readers.</p></div></div></main></form></body></html>",
        "visible ".repeat(60)
    );
    assert_eq!(
        gate_labels(&extract_default(&wrapped)),
        (vec!["Renew a loan"], vec![])
    );
    assert!(extract_revealing(&wrapped, RevealPolicy::Disclosures).contains("RENEW-TEXT"));

    // Directly inside the content root there is no wrapper to tie the two together.
    let html = format!(
        "<html><head><style>.body {{ display: none }}</style></head><body><main><h1>Borrowing</h1>\
         <p>{}</p><button>Open</button><div class=body>{hidden}</div></main></body></html>",
        "visible ".repeat(60)
    );
    assert!(extract_default(&html).ui_gates.is_empty());
    assert!(!extract_revealing(&html, RevealPolicy::All).contains("SECRET-TEXT"));
}

#[test]
fn a_flat_run_of_buttons_and_closed_panels_pairs_each_button_with_the_panel_after_it() {
    let answers = [
        "FIRST-ANSWER the car park is behind the main building.",
        "SECOND-ANSWER the cafe serves hot food until three.",
    ];
    let html = styled_page(
        "",
        120,
        &format!(
            "<button aria-expanded=false>Where do I park?</button><div hidden><p>{}</p></div>\
             <button aria-expanded=false>Is there a cafe?</button><div hidden><p>{}</p></div>",
            answers[0], answers[1]
        ),
    );
    let doc = extract_default(&html);
    assert_eq!(
        gate_labels(&doc),
        (vec!["Where do I park?", "Is there a cafe?"], vec![])
    );
    let revealed = extract_revealing(&html, RevealPolicy::Disclosures);
    let first = revealed.find("FIRST-ANSWER").expect("first answer");
    let second = revealed.find("SECOND-ANSWER").expect("second answer");
    assert!(revealed.find("Disclosure: Where do I park?").unwrap() < first);
    assert!(revealed[first..]
        .find("Disclosure: Is there a cafe?")
        .is_some());
    assert!(first < second);

    // A closed block before the button is still its panel when no other button owns it.
    let read_more = styled_page(
        "",
        120,
        "<div hidden><p>MORE-TEXT the rest of the notice continues here.</p></div>\
         <button aria-expanded=false>Read more</button>",
    );
    assert!(extract_revealing(&read_more, RevealPolicy::Disclosures).contains("MORE-TEXT"));

    // Two closed blocks with no button between them remain a guess, so neither is taken.
    let ambiguous = styled_page(
        "",
        120,
        "<div hidden><p>BEFORE-TEXT one closed block of reasonable length.</p></div>\
         <button aria-expanded=false>Toggle</button>\
         <div hidden><p>AFTER-TEXT another closed block of reasonable length.</p></div>",
    );
    let doc = extract_default(&ambiguous);
    assert_eq!(gate_labels(&doc), (vec![], vec!["Toggle"]));
}

#[test]
fn panels_closed_by_the_stylesheet_are_gated_and_revealed_like_any_closed_panel() {
    let faq = styled_page(
        ".answer--closed { display: none }",
        200,
        "<div class=item><h3><button aria-expanded=true aria-controls=a1>Who can join?</button></h3>\
         <div class=answer id=a1><p>OPEN-ANSWER anyone who lives in the county can join.</p></div></div>\
         <div class=item><h3><button aria-expanded=false aria-controls=a2>How long does a card last?</button></h3>\
         <div class='answer answer--closed' id=a2><p>CLOSED-ANSWER a card lasts three years.</p></div></div>",
    );
    let doc = extract_default(&faq);
    assert!(doc.content.contains("OPEN-ANSWER"));
    assert!(!doc.content.contains("CLOSED-ANSWER"));
    assert_eq!(
        gate_labels(&doc),
        (vec!["How long does a card last?"], vec![])
    );
    let revealed = extract_revealing(&faq, RevealPolicy::Disclosures);
    assert!(revealed.contains("Disclosure: How long does a card last?"));
    assert!(revealed.contains("CLOSED-ANSWER"));

    let tabs = styled_page(
        ".pane { display: none } .pane.is-active { display: block }",
        200,
        "<div role=tablist><button role=tab aria-selected=true aria-controls=t1>Adults</button>\
         <button role=tab aria-selected=false aria-controls=t2>Children</button></div>\
         <div role=tabpanel id=t1 class='pane is-active'><p>ADULT-PANEL twenty items at a time.</p></div>\
         <div role=tabpanel id=t2 class=pane><p>CHILD-PANEL ten items at a time.</p></div>",
    );
    let doc = extract_default(&tabs);
    assert!(doc.content.contains("ADULT-PANEL"));
    assert!(!doc.content.contains("CHILD-PANEL"));
    assert_eq!(gate_labels(&doc), (vec!["Children"], vec![]));
    let revealed = extract_revealing(&tabs, RevealPolicy::Tabs);
    assert!(revealed.contains("Tab: Children"));
    assert!(revealed.contains("CHILD-PANEL"));
}

#[test]
fn stylesheet_hidden_descendant_is_excluded_from_gate_label_and_rescued_heading() {
    let html = styled_page(
        ".off { display: none }",
        200,
        "<button aria-expanded=\"false\" aria-controls=\"p\">Read<span class=\"off\">MASK</span></button>\
         <div id=\"p\" hidden><p>PANEL-BODY-TEXT with enough detail to be extracted cleanly.</p></div>",
    );
    let doc = extract_default(&html);
    let (in_dom, unmounted) = gate_labels(&doc);
    assert_eq!(in_dom, vec!["Read"]);
    assert!(unmounted.is_empty());
    assert!(!in_dom.iter().chain(&unmounted).any(|l| l.contains("MASK")));
    assert!(!doc.content.contains("MASK"));

    let revealed = extract_revealing(&html, RevealPolicy::Disclosures);
    assert!(revealed.contains("Disclosure: Read"));
    assert!(!revealed.contains("MASK"));
    assert!(revealed.contains("PANEL-BODY-TEXT"));
}

#[test]
fn aria_hidden_case_and_whitespace_variants_are_pruned() {
    let html = "<html><body><main><h1>Title</h1>\
        <p>Visible article text.</p>\
        <span aria-hidden=\"TRUE\">SECRET_UPPER</span>\
        <div aria-hidden=\" true \">SECRET_SPACED</div>\
        </main></body></html>";
    let doc = extract_default(html);
    assert!(doc.content.contains("Visible article text."));
    assert!(!doc.content.contains("SECRET_UPPER"));
    assert!(!doc.content.contains("SECRET_SPACED"));
}

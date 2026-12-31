//! Plan disclosure rescue against the same DOM and stylesheet used by
//! pruning. The public gate descriptors and output cues have no DOM inputs.

use std::collections::{HashMap, HashSet};

use crate::extract::html_tree::{Element, Html, Node, NodeId, NodeRef};
use crate::extract::ui_gates::{
    assign_gate_id, compute_presence, sanitize_cue_label, UiGateDescriptor, UiGateKind,
    MAX_EXPANDED_PANELS, MAX_UI_GATES, MAX_UI_GATE_HEADING_BYTES, MAX_UI_GATE_LABELS,
    MAX_UI_GATE_LABEL_BYTES,
};
use crate::extract::{ExtractionScope, OutputFormat, RevealPolicy};

use super::{
    classify_element_visibility, doc_has_content_landmark,
    extract_bounded_visible_text_with_stylesheet, has_any_role, has_boilerplate_pattern_attr,
    has_class_token, has_h1_descendant, is_closed_block, is_heading_tag, is_inert_tag,
    is_landmark_element, parse_html_dimension, select_root_id, should_emit_rescued_heading,
    ElementVisibility, NodeMetrics, PanelStyle, RescuedPanelKind, RescuedPanelMeta,
    StaticStylesheet, BOILERPLATE_ROLES,
};

fn attr_eq_ci(el: &Element, attr: &str, expected: &str) -> bool {
    el.attr(attr)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(expected))
}

fn has_word_ci(text: &str, words: &[&str]) -> bool {
    text.split(|c: char| !c.is_alphanumeric())
        .any(|w| words.iter().any(|t| w.eq_ignore_ascii_case(t)))
}

fn aria_label(node: NodeRef<'_>) -> Option<String> {
    node.value()
        .as_element()?
        .attr("aria-label")
        .and_then(sanitize_cue_label)
}

fn control_label(
    node: NodeRef<'_>,
    stylesheet: &StaticStylesheet,
    aria_first: bool,
) -> Option<String> {
    let vis =
        || extract_bounded_visible_text_with_stylesheet(node, MAX_UI_GATE_LABEL_BYTES, stylesheet);
    if aria_first {
        aria_label(node).or_else(vis)
    } else {
        vis().or_else(|| aria_label(node))
    }
}

// ── Single-pass O(N) disclosure & UI-gate analyzer ─────────────

/// What gate planning found beyond the gates themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::extract) struct GateNotes {
    /// `MAX_EXPANDED_PANELS` stopped a requested reveal short.
    pub(in crate::extract) reveal_capped: bool,
    /// Bytes of text inside the content root that the page closes with CSS, a
    /// hiding class or `hidden`, and that no gate names and no reveal reached.
    pub(in crate::extract) withheld_hidden_bytes: usize,
}

#[derive(Default)]
pub(super) struct DisclosurePlan {
    unresolved_trigger: bool,
    pub(super) notes: GateNotes,
    pub(super) baseline_root_id: Option<NodeId>,
    pub(super) baseline_root_bytes: usize,
    pub(super) rescued_panels: HashMap<NodeId, RescuedPanelMeta>,
    pub(super) pending_gates: Vec<PendingUiGate>,
}

pub(super) struct PendingUiGate {
    kind: UiGateKind,
    section_heading: Option<String>,
    active_label: Option<String>,
    capped: bool,
    opaque_only: bool,
    items: Vec<PendingGateItem>,
}

impl PendingUiGate {
    fn single(kind: UiGateKind, section_heading: &Option<String>, item: PendingGateItem) -> Self {
        let opaque_only = matches!(item, PendingGateItem::Opaque { .. });
        Self {
            kind,
            section_heading: section_heading.clone(),
            active_label: None,
            capped: false,
            opaque_only,
            items: vec![item],
        }
    }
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

    fn visible_control<'d>(
        &self,
        doc: &'d Html,
        node_id: NodeId,
        baseline_root_id: NodeId,
        doc_has_landmark: bool,
    ) -> Option<(NodeRef<'d>, &NodeAnalysis)> {
        let meta = self.nodes.get(&node_id)?;
        is_visible_in_landmark_control(meta, baseline_root_id, doc_has_landmark, &self.nodes)
            .then(|| Some((doc.tree.get(node_id)?, meta)))?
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

pub(super) fn plan_disclosures_and_gates(
    doc: &Html,
    mode: ExtractionScope,
    reveal: RevealPolicy,
    format: OutputFormat,
    stylesheet: &StaticStylesheet,
) -> DisclosurePlan {
    if !matches!(mode, ExtractionScope::Clean | ExtractionScope::Article) {
        return DisclosurePlan::default();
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
    // Preserve collapsed disclosure panels whose own controlling button is still visible
    // and non-inert (e.g. an active page beside a non-blocking cookie consent dialog).
    if state.open_modals.iter().any(|modal| {
        state.nodes.get(&modal.node_id).is_some_and(|m| {
            m.visibility == ElementVisibility::Visible
                && !m.ancestor_hard_excluded
                && m.nearest_hidden_ancestor.is_none()
        })
    }) {
        let actively_controlled_disclosures: HashSet<NodeId> = state
            .disclosure_buttons
            .iter()
            .filter(|btn| {
                state.nodes.get(&btn.node_id).is_some_and(|m| {
                    m.visibility == ElementVisibility::Visible
                        && !m.ancestor_hard_excluded
                        && m.nearest_hidden_ancestor.is_none()
                })
            })
            .filter_map(|btn| {
                doc.tree
                    .get(btn.node_id)
                    .and_then(|n| n.value().as_element())
            })
            .filter_map(|el| el.attr("aria-controls"))
            .flat_map(str::split_ascii_whitespace)
            .filter_map(|ctrl_id| state.ids.get(ctrl_id).copied().flatten())
            .collect();
        for (id, meta) in &mut state.nodes {
            if !actively_controlled_disclosures.contains(id)
                && doc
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

    let is_shown = |p_id: NodeId| {
        state.nodes.get(&p_id).is_some_and(|p_meta| {
            p_meta.visibility == ElementVisibility::Visible
                && p_meta.nearest_hidden_ancestor.is_none()
        })
    };

    for group_key in tab_groups {
        let Some(group) = grouped_tabs.get(&group_key) else {
            continue;
        };
        let mut eligible_tabs: Vec<(&TabCandidate, String)> = Vec::new();
        for tab in group {
            let Some((node, _)) =
                state.visible_control(doc, tab.node_id, baseline_root_id, doc_has_landmark)
            else {
                continue;
            };
            if let Some(label) = control_label(node, state.stylesheet, false) {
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
                if let Some(p_id) = resolved_panel.filter(|&id| is_shown(id)) {
                    active_panel_candidate = Some((p_id, label.clone()));
                }
                continue;
            }
            if !any_selected {
                // Without `aria-selected="true"`, treat visible paired panels as active and hidden ones as gated.
                if let Some(p_id) = resolved_panel {
                    if is_shown(p_id) {
                        active_panel_candidate.get_or_insert((p_id, label.clone()));
                        continue;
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

            if is_shown(p_id) {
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
    const SWITCH_BILLING_WORDS: &[&str] = &[
        "billing", "pricing", "monthly", "annual", "yearly", "plan", "annually",
    ];
    for switch in &state.switches {
        let Some((node, meta)) = state.visible_control(doc, switch.node_id, baseline_root_id, true)
        else {
            continue;
        };
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let label = control_label(node, state.stylesheet, true).or_else(|| {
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
                && ![id, &label]
                    .iter()
                    .any(|s| has_word_ci(s, SWITCH_BILLING_WORDS))
            {
                continue;
            }
            pending_gates.push(PendingUiGate::single(
                UiGateKind::Switch,
                &switch.section_heading,
                PendingGateItem::Unmounted { label },
            ));
        }
    }

    // 3. Pagination controls.
    for pag in &state.pagination_buttons {
        let Some((node, _)) =
            state.visible_control(doc, pag.node_id, baseline_root_id, doc_has_landmark)
        else {
            continue;
        };
        if let Some(label) = extract_bounded_visible_text_with_stylesheet(
            node,
            MAX_UI_GATE_LABEL_BYTES,
            state.stylesheet,
        )
        .filter(|l| is_pagination_label(l))
        {
            pending_gates.push(PendingUiGate::single(
                UiGateKind::Pagination,
                &pag.section_heading,
                PendingGateItem::Unmounted { label },
            ));
        }
    }

    // 4. Open modal overlays blocking sparse prose.
    let root_total_visible = state
        .nodes
        .get(&baseline_root_id)
        .map_or(0, |m| m.visible_text_bytes);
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
        if root_total_visible.saturating_sub(m_meta.visible_text_bytes) < 400 {
            let label = doc.tree.get(modal.node_id).and_then(|n| {
                extract_heading_inside(n, MAX_UI_GATE_LABEL_BYTES, state.stylesheet)
                    .or_else(|| aria_label(n))
            });
            pending_gates.push(PendingUiGate::single(
                UiGateKind::ModalOverlay,
                &modal.section_heading,
                PendingGateItem::Opaque { label },
            ));
        }
    }

    // 5. Visual canvases in sparse sections/landmarks.
    let qualifying_canvases: Vec<(&CanvasCandidate, Option<String>)> = state
        .canvases
        .iter()
        .filter_map(|canvas| {
            let (node, _) =
                state.visible_control(doc, canvas.node_id, baseline_root_id, doc_has_landmark)?;
            let el = node.value().as_element()?;
            let large_dims = el
                .attr("width")
                .and_then(parse_html_dimension)
                .is_some_and(|w| w >= 200)
                && el
                    .attr("height")
                    .and_then(parse_html_dimension)
                    .is_some_and(|h| h >= 120);
            let label = aria_label(node);
            (large_dims || attr_eq_ci(el, "role", "img") || label.is_some())
                .then_some((canvas, label))
        })
        .collect();

    let canvas_count = qualifying_canvases.len();
    for (canvas, label) in qualifying_canvases {
        let section_prose = canvas
            .enclosing_section
            .and_then(|sid| state.nodes.get(&sid))
            .map_or(root_total_visible, |m| m.visible_text_bytes);
        if section_prose < 600 || canvas_count >= 2 {
            pending_gates.push(PendingUiGate::single(
                UiGateKind::VisualCanvas,
                &canvas.section_heading,
                PendingGateItem::Opaque { label },
            ));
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
        let Some((c_node, c_meta)) =
            state.visible_control(doc, disc.node_id, baseline_root_id, doc_has_landmark)
        else {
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

        if pending_disclosures
            .as_ref()
            .is_some_and(|cur| cur.section_heading != disc.section_heading)
        {
            if let Some(g) = pending_disclosures.take().filter(|g| !g.items.is_empty()) {
                gates.push(g);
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

        let panel_ids = match targets {
            Some(panel_ids) if !panel_ids.is_empty() => panel_ids,
            _ => {
                if label.chars().filter(|c| c.is_alphabetic()).count() >= 3 {
                    group.items.push(PendingGateItem::Unmounted { label });
                } else {
                    unresolved |= reveal;
                }
                continue;
            }
        };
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
                        super::surviving_preview_nodes(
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
            let hidden_or_collapsed = pm.visibility
                == ElementVisibility::StructuralDisclosureHidden
                || pm.nearest_hidden_ancestor.is_some()
                || pm.panel_style == PanelStyle::Collapsed
                || (pm.panel_style == PanelStyle::Clipped && reserved.contains(pid))
                || (!doc_has_landmark && !pm.heading_or_landmark);
            !pm.ancestor_hard_excluded
                && pm.visibility != ElementVisibility::HardExcluded
                && hidden_ancestors_all_rescued(pm, &state.nodes, &ledger.rescued_panels)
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

pub(super) fn finalize_ui_gates(
    pending_gates: &[PendingUiGate],
    surviving_rescued: &HashSet<NodeId>,
) -> Vec<UiGateDescriptor> {
    let mut out = Vec::new();
    let mut occurrences = HashMap::new();
    let push_label = |dst: &mut Vec<String>, label: &str| {
        if dst.len() < MAX_UI_GATE_LABELS {
            dst.push(label.to_string());
        }
    };

    for gate in pending_gates {
        if out.len() >= MAX_UI_GATES {
            break;
        }
        let (mut in_dom_labels, mut unmounted_labels) = (Vec::new(), Vec::new());
        let (mut in_dom_count, mut unmounted_count) = (0usize, 0usize);
        for item in &gate.items {
            match item {
                PendingGateItem::Expanded { panel_ids, label }
                    if !panel_ids.iter().all(|id| surviving_rescued.contains(id)) =>
                {
                    unmounted_count += 1;
                    push_label(&mut unmounted_labels, label);
                }
                PendingGateItem::Expanded { .. } => {}
                PendingGateItem::InDom { label } => {
                    in_dom_count += 1;
                    push_label(&mut in_dom_labels, label);
                }
                PendingGateItem::Unmounted { label } => {
                    unmounted_count += 1;
                    push_label(&mut unmounted_labels, label);
                }
                PendingGateItem::Opaque { label } => {
                    unmounted_count += 1;
                    if let Some(l) = label {
                        push_label(&mut unmounted_labels, l);
                    }
                }
            }
        }
        let gated_count = in_dom_count + unmounted_count;
        if gated_count == 0 {
            continue;
        }
        let mut desc = UiGateDescriptor {
            identifier: String::new(),
            kind: gate.kind,
            presence: compute_presence(gate.opaque_only, in_dom_count > 0, unmounted_count > 0),
            section_heading: gate.section_heading.clone(),
            in_dom_labels,
            unmounted_labels,
            gated_count,
            capped: gate.capped,
            active_label: gate.active_label.clone(),
            untrusted_content: true,
        };
        assign_gate_id(&mut desc, &mut occurrences);
        out.push(desc);
    }

    out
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
    #[derive(Default)]
    struct AccFrame {
        heading_or_landmark: bool,
        has_table: bool,
        metrics: NodeMetrics,
        vis_bytes: usize,
        struct_bytes: usize,
        closed_bytes: usize,
        propagate_metrics: bool,
    }

    impl AccFrame {
        fn merge_into(&self, parent: &mut Self) {
            if parent.propagate_metrics {
                parent.metrics.accumulate(self.metrics);
            }
            parent.heading_or_landmark |= self.heading_or_landmark;
            parent.has_table |= self.has_table;
            parent.vis_bytes += self.vis_bytes;
            parent.struct_bytes += self.struct_bytes;
            parent.closed_bytes += self.closed_bytes;
        }
    }

    struct ExitElement {
        panel_style: PanelStyle,
        node_id: NodeId,
        acc_idx: usize,
        parent_acc_idx: usize,
        enter: u32,
        visibility: ElementVisibility,
        has_bp_attr: bool,
        ctx: WalkContext,
        child_in_visible: bool,
        saved_heading_state: Option<(u8, Option<String>)>,
    }

    enum Step<'a> {
        Enter(NodeRef<'a>, WalkContext, usize),
        Exit(ExitElement),
    }

    let mut accs = vec![AccFrame {
        propagate_metrics: true,
        ..Default::default()
    }];
    let mut stack = vec![Step::Enter(root, root_ctx, 0)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Exit(f) => {
                let acc = accs.pop().expect("balanced analyze_tree accumulator");
                debug_assert_eq!(accs.len(), f.acc_idx);
                if let Some((lvl, heading)) = f.saved_heading_state {
                    state.current_heading_level = lvl;
                    state.current_section_heading = heading;
                }
                let exit = state.seq;
                state.seq += 1;
                if f.child_in_visible && state.collect_baseline_metrics {
                    state.baseline_metrics.insert(f.node_id, acc.metrics);
                }
                state.nodes.insert(
                    f.node_id,
                    NodeAnalysis {
                        enter: f.enter,
                        exit,
                        panel_style: f.panel_style,
                        heading_or_landmark: acc.heading_or_landmark,
                        has_table: acc.has_table,
                        visibility: f.visibility,
                        has_boilerplate_attr: f.has_bp_attr,
                        in_boilerplate_ancestor: f.ctx.in_boilerplate,
                        enclosing_landmark: f.ctx.enclosing_landmark,
                        nearest_tablist: f.ctx.nearest_tablist,
                        ancestor_hard_excluded: f.ctx.ancestor_hard_excluded,
                        nearest_hidden_ancestor: f.ctx.nearest_hidden_ancestor,
                        visible_text_bytes: acc.vis_bytes,
                        structural_text_bytes: acc.struct_bytes,
                        closed_text_bytes: acc.closed_bytes,
                    },
                );
                acc.merge_into(&mut accs[f.parent_acc_idx]);
            }
            Step::Enter(node, ctx, parent_acc_idx) => match node.value() {
                Node::Text(text) => {
                    let bytes: usize = text.split_whitespace().map(str::len).sum();
                    let p = &mut accs[parent_acc_idx];
                    if ctx.in_visible_subtree {
                        if p.propagate_metrics {
                            p.metrics.accumulate(NodeMetrics::from_text(
                                text,
                                bytes,
                                ctx.in_code,
                                ctx.in_link,
                            ));
                        }
                        p.vis_bytes += bytes;
                    }
                    if ctx.in_structural_subtree {
                        p.struct_bytes += bytes;
                        if ctx.in_closed_block && !ctx.in_boilerplate {
                            p.closed_bytes += bytes;
                        }
                    }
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
                    if (tag == "dialog" && el.attr("open").is_some())
                        || (has_any_role(el, &["dialog"]) && attr_eq_ci(el, "aria-modal", "true"))
                    {
                        state.open_modals.push(ControlCandidate {
                            node_id: node.id(),
                            section_heading: state.current_section_heading.clone(),
                        });
                    }
                    let is_bp_el = matches!(tag, "nav" | "footer" | "aside")
                        || (tag == "header" && !has_h1_descendant(node))
                        || has_any_role(el, BOILERPLATE_ROLES)
                        || has_any_role(el, &["dialog"])
                        || has_bp_attr;
                    let is_landmark = is_landmark_element(el);
                    let visibility = if el.attr("inert").is_some()
                        && ((ctx.enclosing_landmark.is_none()
                            && el.attr("id").is_none_or(|id| id.trim().is_empty()))
                            || is_landmark
                            || is_bp_el
                            || ctx.in_boilerplate
                            || tag == "dialog")
                    {
                        ElementVisibility::HardExcluded
                    } else {
                        match classify_element_visibility(el) {
                            ElementVisibility::Visible
                                if state.stylesheet.structurally_hides(el) =>
                            {
                                ElementVisibility::StructuralDisclosureHidden
                            }
                            v => v,
                        }
                    };
                    let saved_heading_state = is_landmark.then(|| {
                        let prev = (
                            state.current_heading_level,
                            state.current_section_heading.take(),
                        );
                        state.current_heading_level = 2;
                        prev
                    });
                    let enclosing_landmark =
                        is_landmark.then_some(node.id()).or(ctx.enclosing_landmark);
                    let enclosing_section = (is_landmark || tag == "section")
                        .then_some(node.id())
                        .or(ctx.enclosing_section);
                    let is_tablist = role.is_some_and(|r| r.eq_ignore_ascii_case("tablist"))
                        || (matches!(tag, "ul" | "ol" | "div") && has_bootstrap_tablist_class(el));
                    let nearest_tablist = is_tablist.then_some(node.id()).or(ctx.nearest_tablist);
                    let child_in_visible =
                        ctx.in_visible_subtree && visibility == ElementVisibility::Visible;
                    if child_in_visible && !ctx.in_boilerplate && !is_bp_el && is_heading_tag(tag) {
                        if let Some(lvl) = tag.as_bytes().get(1).and_then(|b| b.checked_sub(b'0')) {
                            state.current_heading_level = lvl;
                        }
                        if let Some(txt) = extract_bounded_visible_text_with_stylesheet(
                            node,
                            MAX_UI_GATE_HEADING_BYTES,
                            state.stylesheet,
                        ) {
                            state.current_section_heading = Some(txt);
                        }
                    }
                    if role.is_some_and(|r| r.eq_ignore_ascii_case("tabpanel"))
                        || has_class_token(el, "tab-pane")
                    {
                        state.tabpanels.insert(node.id());
                        for tok in el
                            .attr("aria-labelledby")
                            .into_iter()
                            .flat_map(str::split_whitespace)
                        {
                            state
                                .aria_labelledby_panels
                                .entry(tok)
                                .or_default()
                                .push(node.id());
                        }
                    }
                    let is_disabled =
                        el.attr("disabled").is_some() || attr_eq_ci(el, "aria-disabled", "true");
                    let is_aria_tab = has_any_role(el, &["tab"]);
                    let is_bs_tab = !is_aria_tab && is_bootstrap_tab_trigger(el);
                    if (is_aria_tab || is_bs_tab) && !is_disabled {
                        let aria_selected = if attr_eq_ci(el, "aria-selected", "true") {
                            Some(true)
                        } else if attr_eq_ci(el, "aria-selected", "false") {
                            Some(false)
                        } else if is_bs_tab {
                            let li_active = node.parent().is_some_and(|p| {
                                matches!(p.value(), Node::Element(pe) if pe.name() == "li" && has_class_token(pe, "active"))
                            });
                            Some(has_class_token(el, "active") || li_active)
                        } else {
                            None
                        };
                        let group_key = ctx.nearest_tablist.map_or_else(
                            || {
                                let pid = node.parent().map_or(node.id(), |p| p.id());
                                *state.parent_tab_counts.entry(pid).or_insert(0) += 1;
                                TabGroupKey::Parent(pid)
                            },
                            TabGroupKey::Tablist,
                        );
                        state.tabs.push(TabCandidate {
                            node_id: node.id(),
                            group_key,
                            heading_level: state.current_heading_level,
                            section_heading: state.current_section_heading.clone(),
                            aria_selected,
                        });
                    }
                    if !ctx.in_form && enclosing_landmark.is_some() && el.attr("form").is_none() {
                        if tag == "label"
                            && !ctx.in_boilerplate
                            && !ctx.ancestor_hard_excluded
                            && ctx.nearest_hidden_ancestor.is_none()
                            && visibility == ElementVisibility::Visible
                        {
                            if let Some(id) = el.attr("for") {
                                state.labels.insert(id, node.id());
                            }
                        }
                        let toggle = tag == "input"
                            && el.attr("type") == Some("checkbox")
                            && el.attr("id").is_some_and(|id| {
                                id.split(['-', '_']).any(|t| {
                                    matches!(t, "billing" | "pricing" | "toggle" | "switch")
                                })
                            });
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
                        let implicit = tag == "button"
                            && role.is_none()
                            && !ctx.in_content_form
                            && [
                                "aria-expanded",
                                "aria-controls",
                                "aria-haspopup",
                                "aria-pressed",
                            ]
                            .iter()
                            .all(|n| el.attr(n).is_none())
                            && el
                                .attr("type")
                                .is_none_or(|t| t.trim().eq_ignore_ascii_case("button"));
                        let explicit = attr_eq_ci(el, "aria-expanded", "false")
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
                            });
                        if implicit || explicit {
                            state.disclosure_buttons.push(DisclosureCandidate {
                                node_id: node.id(),
                                heading_level: state.current_heading_level,
                                section_heading: state.current_section_heading.clone(),
                                implicit,
                            });
                        }
                        if !(ctx.in_form
                            && tag == "button"
                            && el
                                .attr("type")
                                .is_none_or(|t| t.trim().eq_ignore_ascii_case("submit")))
                        {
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
                    let child_ctx = WalkContext {
                        enclosing_landmark,
                        enclosing_section,
                        nearest_tablist,
                        nearest_hidden_ancestor: (visibility
                            == ElementVisibility::StructuralDisclosureHidden)
                            .then_some(node.id())
                            .or(ctx.nearest_hidden_ancestor),
                        in_boilerplate: ctx.in_boilerplate || is_bp_el,
                        in_form: ctx.in_form || tag == "form",
                        in_content_form: (ctx.in_content_form && !is_landmark) || tag == "form",
                        in_radio: ctx.in_radio || role == Some("radio"),
                        ancestor_hard_excluded: ctx.ancestor_hard_excluded
                            || visibility == ElementVisibility::HardExcluded,
                        in_link: ctx.in_link || is_nav_control,
                        in_code: ctx.in_code || matches!(tag, "pre" | "code"),
                        in_visible_subtree: child_in_visible,
                        in_structural_subtree: ctx.in_structural_subtree
                            && visibility != ElementVisibility::HardExcluded,
                        in_closed_block: ctx.in_closed_block
                            || (visibility == ElementVisibility::StructuralDisclosureHidden
                                && is_closed_block(el, state.stylesheet)),
                    };
                    let acc_idx = accs.len();
                    accs.push(AccFrame {
                        heading_or_landmark: is_heading_tag(tag) || is_landmark_element(el),
                        has_table: tag == "table",
                        metrics: if child_in_visible {
                            NodeMetrics::from_element(el, is_nav_control && !ctx.in_link)
                        } else {
                            NodeMetrics::default()
                        },
                        propagate_metrics: child_in_visible,
                        ..Default::default()
                    });
                    stack.push(Step::Exit(ExitElement {
                        panel_style: super::panel_style(el),
                        node_id: node.id(),
                        acc_idx,
                        parent_acc_idx,
                        enter,
                        visibility,
                        has_bp_attr,
                        ctx: WalkContext {
                            enclosing_landmark,
                            nearest_tablist,
                            ..ctx
                        },
                        child_in_visible,
                        saved_heading_state,
                    }));
                    stack.extend(
                        node.children()
                            .rev()
                            .map(|c| Step::Enter(c, child_ctx, acc_idx)),
                    );
                }
                _ => stack.extend(
                    node.children()
                        .rev()
                        .map(|c| Step::Enter(c, ctx, parent_acc_idx)),
                ),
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
    const BILLING_WORDS: &[&str] = &[
        "bill",
        "billing",
        "plan",
        "plans",
        "price",
        "pricing",
        "tier",
        "subscription",
    ];
    text.contains(['$', '€', '£']) || has_word_ci(text, BILLING_WORDS)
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

    let reverse_target = tab_el
        .attr("id")
        .filter(|s| !s.is_empty() && state.unique_id(s).is_some())
        .and_then(|cid| state.aria_labelledby_panels.get(cid))
        .filter(|list| list.len() == 1)
        .map(|list| list[0]);

    let candidate_id = if let Some(pid) = forward_target {
        if let Some(labelled) = doc
            .tree
            .get(pid)
            .and_then(|n| n.value().as_element())
            .and_then(|p_el| p_el.attr("aria-labelledby"))
            .filter(|s| !s.trim().is_empty())
        {
            let cid = tab_el.attr("id").filter(|s| !s.is_empty())?;
            if !labelled.split_whitespace().any(|t| t == cid) {
                return None;
            }
        }
        pid
    } else {
        reverse_target.filter(|_| !has_aria_controls)?
    };

    let p_meta = state.nodes.get(&candidate_id)?;
    if claimed_panels.contains(&candidate_id)
        || !state.tabpanels.contains(&candidate_id)
        || !node_inside(p_meta, baseline_root_id, &state.nodes)
        || p_meta.in_boilerplate_ancestor
        || p_meta.has_boilerplate_attr
        || (doc_has_landmark && p_meta.enclosing_landmark != tab_meta.enclosing_landmark)
        || (p_meta.nearest_tablist.is_some() && p_meta.nearest_tablist != tab_meta.nearest_tablist)
    {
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
    let mut buttons = 0usize;
    matches!(el.name(), "div" | "span")
        && el.attr("role").is_none()
        && node.children().all(|c| match c.value() {
            Node::Text(t) => t.trim().is_empty(),
            Node::Element(ce) => {
                buttons += 1;
                ce.name() == "button"
            }
            _ => true,
        })
        && buttons == 1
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
                let (Some(el), Some(meta)) = (s.value().as_element(), state.nodes.get(&s.id()))
                else {
                    return false;
                };
                if el.attr("id").is_some_and(|id| id.starts_with("S:"))
                    || has_any_role(el, &["tabpanel"])
                {
                    return false;
                }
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

/// The box that the page closes: the panel that a button names, or one that has all of its text.
fn closed_box(panel: NodeRef<'_>, nodes: &HashMap<NodeId, NodeAnalysis>) -> NodeId {
    // More than a wrapper has around its content.
    const MAX_SIBLINGS: usize = 16;
    let mut inner = panel;
    while let Some(meta) = nodes.get(&inner.id()) {
        if meta.visibility != ElementVisibility::Visible
            || meta.panel_style == PanelStyle::Collapsed
        {
            return inner.id();
        }
        let has_all_text = |child: &NodeRef<'_>| {
            nodes.get(&child.id()).is_some_and(|child| {
                child.structural_text_bytes > 0
                    && child.structural_text_bytes == meta.structural_text_bytes
            })
        };
        let mut children = inner.children().take(MAX_SIBLINGS);
        let Some(child) = children.find(has_all_text) else {
            break;
        };
        inner = child;
    }
    panel.id()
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
    let may_be_panel = |id: NodeId| -> Option<bool> {
        let el = ctrl_node.tree().get(id)?.value().as_element()?;
        let meta = state.nodes.get(&id)?;
        let is_page_part = matches!(
            el.name(),
            "html" | "body" | "nav" | "header" | "footer" | "aside" | "dialog" | "form"
        ) || is_landmark_element(el);
        let is_widget = has_any_role(
            el,
            &[
                "menu",
                "menubar",
                "listbox",
                "tooltip",
                "dialog",
                "navigation",
            ],
        );
        let is_boilerplate = meta.in_boilerplate_ancestor || meta.has_boilerplate_attr;
        let is_elsewhere = !node_inside(meta, baseline_root_id, &state.nodes)
            || (doc_has_landmark && meta.enclosing_landmark != ctrl_meta.enclosing_landmark);
        Some(!is_page_part && !is_widget && !is_boilerplate && !is_elsewhere)
    };
    let mut targets = Vec::new();
    let mut seen_large = (candidates.len() > 16).then(|| HashSet::with_capacity(candidates.len()));
    for pid in candidates {
        if !may_be_panel(pid)? {
            return None;
        }
        let closed = closed_box(ctrl_node.tree().get(pid)?, &state.nodes);
        let duplicate = match seen_large.as_mut() {
            Some(set) => !set.insert(closed),
            None => targets.contains(&closed),
        };
        if duplicate || claimed_panels.contains(&closed) || !may_be_panel(closed)? {
            return None;
        }
        targets.push(closed);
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
    matches!(el.name(), "a" | "button")
        && ["data-toggle", "data-bs-toggle"]
            .iter()
            .any(|attr| attr_eq_ci(el, attr, "tab") || attr_eq_ci(el, attr, "pill"))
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

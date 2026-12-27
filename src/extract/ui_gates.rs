//! Public gate descriptors, identifiers, cues and reconciliation of browser
//! reveal results. DOM discovery and rescue planning live in dom/disclosures.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::{floor_char_boundary, ExtractionScope, OutputFormat};
use crate::surface::Surface;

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
pub fn ui_gate_identifier(gate: &UiGateDescriptor, occurrence_index: usize) -> String {
    let mut buf = Vec::with_capacity(128);
    push_len_prefixed(&mut buf, gate.kind.as_str().as_bytes());
    push_len_prefixed(&mut buf, gate.presence.as_str().as_bytes());
    push_opt_len_prefixed(&mut buf, gate.section_heading.as_deref());
    push_opt_len_prefixed(&mut buf, gate.active_label.as_deref());
    push_slice_len_prefixed(&mut buf, &gate.in_dom_labels);
    push_slice_len_prefixed(&mut buf, &gate.unmounted_labels);
    buf.push(u8::from(gate.capped));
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

    fn action(self, surface: Surface, reveal: &str) -> Option<String> {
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
    surface: Surface,
) -> Option<String> {
    format_ui_gates_cue_with_details(gates, in_dom_rescue, surface, true)
}

/// Formats the `UI-Gated:` cue line, omitting untrusted labels unless `include_details`.
pub fn format_ui_gates_cue_with_details(
    gates: &[UiGateDescriptor],
    in_dom_rescue: InDomRescue,
    surface: Surface,
    include_details: bool,
) -> Option<String> {
    const LABELS: [(&str, &str, &str); 8] = [
        ("tab", "tabs", " in DOM"),
        ("disclosure", "disclosures", " in DOM"),
        ("unmounted tab", "unmounted tabs", ""),
        ("unmounted disclosure", "unmounted disclosures", ""),
        ("switch", "switches", ""),
        ("load-more control", "load-more controls", ""),
        ("modal overlay", "modal overlays", ""),
        ("visual canvas", "visual canvases", ""),
    ];
    if gates.is_empty() {
        return None;
    }

    // [in_dom_tab, in_dom_disc, unmounted_tab, unmounted_disc, switch, pagination, modal, canvas]
    let mut counts = [0usize; 8];
    let mut any_capped = false;
    let mut visible_labels = Vec::new();
    for gate in gates {
        any_capped |= gate.capped;
        if include_details {
            collect_cue_labels(&mut visible_labels, gate);
        }
        match gate.kind {
            UiGateKind::Tablist | UiGateKind::Disclosure => {
                let base = usize::from(gate.kind == UiGateKind::Disclosure);
                match gate.presence {
                    UiGatePresence::InDom => counts[base] += gate.gated_count,
                    UiGatePresence::Unmounted | UiGatePresence::Opaque => {
                        counts[2 + base] += gate.gated_count;
                    }
                    UiGatePresence::Mixed => {
                        let in_dom = gate.in_dom_labels.len();
                        counts[base] += in_dom;
                        counts[2 + base] += gate.gated_count.saturating_sub(in_dom);
                    }
                }
            }
            UiGateKind::Switch => counts[4] += gate.gated_count,
            UiGateKind::Pagination => counts[5] += gate.gated_count,
            UiGateKind::ModalOverlay => counts[6] += gate.gated_count,
            UiGateKind::VisualCanvas => counts[7] += gate.gated_count,
        }
    }

    let summary_parts: Vec<String> = counts
        .iter()
        .zip(LABELS)
        .filter(|(&n, _)| n > 0)
        .map(|(&n, (sg, pl, suffix))| format!("{}{suffix}", plural(n, sg, pl)))
        .collect();
    if summary_parts.is_empty() {
        return None;
    }
    let in_dom_total = counts[0] + counts[1];
    let has_unmounted = counts[2] + counts[3] > 0;
    let has_opaque = counts[4] + counts[5] + counts[6] + counts[7] > 0;

    let action = if any_capped && !has_unmounted {
        return Some(format!(
            "UI-Gated: {in_dom_total} additional in-DOM panels omitted by {MAX_EXPANDED_PANELS}-panel cap"
        ));
    } else if !any_capped
        && in_dom_total > 0
        && !has_unmounted
        && in_dom_rescue != InDomRescue::Unavailable
    {
        let reveal = match (counts[0] > 0, counts[1] > 0) {
            (true, true) => "all",
            (false, true) => "disclosures",
            _ => "tabs",
        };
        in_dom_rescue.action(surface, reveal)
    } else if has_unmounted || has_opaque {
        Some(
            match (counts[0] + counts[2] > 0, counts[1] + counts[3] > 0) {
                (true, true) => surface.fetch_action("reveal", "all"),
                (true, false) => surface.fetch_action("reveal", "tabs"),
                (false, true) => surface.fetch_action("reveal", "disclosures"),
                (false, false) => {
                    let flag = match surface {
                        Surface::CliFetch => "--no-navigate",
                        Surface::CliExtract | Surface::CliSearch => "pleb fetch --no-navigate",
                        Surface::McpFetch => "no_navigate=true",
                        _ => "pleb_fetch no_navigate=true",
                    };
                    format!("escalate to browser or attach via {flag}")
                }
            },
        )
    } else if matches!(surface, Surface::McpFetch | Surface::McpExtract) {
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

pub(super) fn compute_presence(
    opaque: bool,
    has_in_dom: bool,
    has_unmounted: bool,
) -> UiGatePresence {
    match (opaque, has_in_dom, has_unmounted) {
        (true, _, _) => UiGatePresence::Opaque,
        (false, true, true) => UiGatePresence::Mixed,
        (false, true, false) => UiGatePresence::InDom,
        (false, false, _) => UiGatePresence::Unmounted,
    }
}

pub(super) fn assign_gate_id(
    gate: &mut UiGateDescriptor,
    occurrences: &mut HashMap<(UiGateKind, Option<String>), usize>,
) {
    let occ = occurrences
        .entry((gate.kind, gate.section_heading.clone()))
        .or_insert(0);
    let idx = *occ;
    *occ += 1;
    gate.identifier = ui_gate_identifier(gate, idx);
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
        .filter_map(|(kind, label)| Some((*kind, sanitize_cue_label(label)?.to_ascii_lowercase())))
        .collect();
    let mut occurrences = HashMap::new();
    let mut updated = Vec::with_capacity(ui_gates.len());

    for mut gate in ui_gates.drain(..) {
        if reveal_capped && matches!(gate.kind, UiGateKind::Tablist | UiGateKind::Disclosure) {
            gate.capped = true;
        }
        let is_revealed = |label: &str| {
            sanitize_cue_label(label).is_some_and(|clean| {
                let needle = clean.to_ascii_lowercase();
                normalized_revealed
                    .iter()
                    .any(|(k, l)| *k == gate.kind && l == &needle)
            })
        };
        let before = gate.in_dom_labels.len() + gate.unmounted_labels.len();
        gate.in_dom_labels.retain(|l| !is_revealed(l));
        gate.unmounted_labels.retain(|l| !is_revealed(l));
        gate.gated_count = gate
            .gated_count
            .saturating_sub(before - (gate.in_dom_labels.len() + gate.unmounted_labels.len()));
        if gate.gated_count == 0 {
            continue;
        }
        gate.presence = compute_presence(
            gate.presence == UiGatePresence::Opaque,
            !gate.in_dom_labels.is_empty(),
            !gate.unmounted_labels.is_empty(),
        );
        assign_gate_id(&mut gate, &mut occurrences);
        updated.push(gate);
    }

    *ui_gates = updated;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{extract_document_parsed, ExtractOptions, ExtractionScope, RevealPolicy};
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

    #[test]
    fn switches_do_not_require_browser_reveal_or_hide_panel_actions() {
        use crate::extract::{ExtractOptions, ParsedHtml};
        use crate::surface::Surface;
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

    fn headings(markdown: &str) -> Vec<&str> {
        markdown.lines().filter(|l| l.starts_with('#')).collect()
    }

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
}

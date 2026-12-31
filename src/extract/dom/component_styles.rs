//! What the styles in a shadow root hide.
//!
//! They are for that root only, so they cannot join the page's sheet, and the page's sheet is not for it either.
//! What they hide is written into the `style` of the elements, where all later steps look. For pages from a browser,
//! `cef/shadow_dom.js` has done so.

use super::super::html_tree::{Element, Html, Node, NodeId, NodeRef};
use super::StaticStylesheet;

/// Marks elements that the page's sheet is not for. No attribute in a page has capital letters in its name.
pub(super) const IN_COMPONENT: &str = "inComponent";
/// Marks slots that stay around their content, so that no component around theirs fills them again.
pub(super) const FILLED: &str = "slotFilled";

pub(super) fn is_shadow_root(element: &Element) -> bool {
    element.name() == "template"
        && element.attr("shadowrootmode").is_some_and(|mode| {
            let mode = mode.trim();
            mode.eq_ignore_ascii_case("open") || mode.eq_ignore_ascii_case("closed")
        })
}

pub(in crate::extract) fn settle(html: &mut Html) {
    let roots: Vec<NodeId> = html
        .elements()
        .filter(|(_, element)| is_shadow_root(element))
        .map(|(node, _)| node.id())
        .collect();
    for root in roots {
        let root = html.tree.get(root).expect("it was just found");
        let sheet = StaticStylesheet::of_component(root);
        let elements: Vec<(NodeId, Option<&str>)> = elements_of(root)
            .map(|(node, element)| (node, sheet.hiding_style(element)))
            .collect();
        for (node, hiding) in elements {
            let mut node = html.tree.get_mut(node).expect("it was just found");
            let Node::Element(element) = node.value() else {
                continue;
            };
            if let Some(hiding) = hiding {
                let style = match element.attr("style") {
                    Some(style) => format!("{style};{hiding}"),
                    None => hiding.to_owned(),
                };
                element.set_attr("style", style);
            }
            // The page's sheet goes by these two.
            if element.attr("class").or(element.attr("id")).is_some() {
                element.set_attr(IN_COMPONENT, String::new());
            }
        }
    }
}

/// The elements of a shadow root, without those of templates in it.
fn elements_of(root: NodeRef<'_>) -> impl Iterator<Item = (NodeId, &Element)> {
    let mut waiting: Vec<NodeRef<'_>> = root.children().collect();
    std::iter::from_fn(move || loop {
        let node = waiting.pop()?;
        let element = node.value().as_element();
        if element.is_none_or(|element| element.name() != "template") {
            waiting.extend(node.children());
        }
        if let Some(element) = element {
            return Some((node.id(), element));
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::extract::{extract_document, ExtractOptions, ExtractionScope, RevealPolicy};

    fn read(body: &str, scope: ExtractionScope, reveal: RevealPolicy) -> String {
        let page = format!(
            "<!doctype html><title>Bags</title><main><h1>Bag fees</h1>\
             <p>Enough words before the component to be read as the text of a page.</p>{body}\
             <p>Enough words after the component to be read as the text of a page.</p></main>"
        );
        let url = "https://example.com/".parse().unwrap();
        let options = ExtractOptions {
            scope,
            reveal,
            ..Default::default()
        };
        let read = extract_document(&page, &url, Some("text/html"), &options);
        read.unwrap().content
    }

    fn component(css: &str, inside: &str, light: &str) -> String {
        format!("<x-fees><template shadowrootmode=open><style>{css}</style>{inside}</template>{light}</x-fees>")
    }

    /// Reads a page with SHOWN or HIDDEN in it: the one comes out in every scope, the other in the full one only.
    fn check(body: &str) {
        for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
            let text = read(body, scope, RevealPolicy::None);
            assert!(!text.contains("HIDDEN"), "{scope:?} {body}\n{text}");
            assert_eq!(text.contains("SHOWN"), body.contains("SHOWN"), "{body}");
            assert!(text.contains("words after"), "{body}\n{text}");
        }
        let full = read(body, ExtractionScope::Full, RevealPolicy::None);
        for word in ["SHOWN", "HIDDEN"] {
            assert_eq!(full.contains(word), body.contains(word), "{body}\n{full}");
        }
    }

    #[test]
    fn styles_of_a_component_hide_in_it_and_nowhere_else() {
        let both = "<p class=x>HIDDEN</p><p>SHOWN</p>";
        for css in [
            ".x{display:none}",
            ".x{visibility:hidden}",
            ".x{opacity:0}",
            ".x{max-height:0;overflow:hidden}",
            "p.x{position:absolute;left:-9999px}",
            "@media (min-width:600px){.x{display:none}}",
            ".x{display:block}.x{display:none}",
        ] {
            check(&component(css, both, ""));
        }
        let hides = ".x{display:none}";
        // The page and the other components have styles of their own.
        check(&(component(hides, "<p>one</p>", "") + "<p class=x>SHOWN</p>"));
        check(&(component(hides, "", "") + &component("", "<p class=x>SHOWN</p>", "")));
        check(&component(
            hides,
            &component("", "<p class=x>SHOWN</p>", ""),
            "",
        ));
        check(&component(hides, "<slot></slot>", "<p class=x>SHOWN</p>"));
        let page = "<style>.x{display:none}</style>";
        check(&(page.to_owned() + &component("", "<p class=x>SHOWN</p>", "")));
        check(&(page.to_owned() + &component("", "<slot></slot>", "<p class=x>HIDDEN</p>")));
    }

    #[test]
    fn what_goes_into_a_hidden_slot_is_hidden() {
        let hides = ".x{display:none}";
        let light = "<p>HIDDEN</p>";
        let named = "<p slot=a>HIDDEN</p><p slot=b>SHOWN</p>";
        check(&component(hides, "<div class=x><slot></slot></div>", light));
        check(&component(hides, "<slot class=x></slot>", light));
        check(&component("", "<slot hidden></slot>", light));
        check(&component(hides, "<slot class=x>HIDDEN</slot>", ""));
        // The slot of the inner component is not for what the outer one gets.
        let inner = component(hides, "<slot class=x></slot>", light);
        let outer = component("", &(inner + "<slot></slot>"), "<p>SHOWN</p>");
        check(&outer);
        check(&component(
            hides,
            "<slot name=a class=x>old</slot><slot name=b></slot>",
            named,
        ));
    }

    #[test]
    fn what_a_component_may_show_again_is_shown() {
        for css in [
            ".x{display:none}:host([open]) .x{display:block}",
            ".x{display:none}.x[open]{display:block}",
            ".x{display:none}.y>.x:not(.z){display:flex}",
            ".x{display:none}div,.y p{display:block}",
            ".x{display:none}*{display:block}",
            r".x{display:none}@media (min-width:600px){.md\:block{display:block}}",
            ".x{display:none}:is(.a, .y) .x{display:block}",
            ".x{display:block}.x:hover{display:none}",
        ] {
            let inside = "<div class=y><p class='x md:block'>SHOWN</p></div>";
            check(&component(css, inside, ""));
        }
        // None of these can show it.
        for css in [
            ".x{display:none}:host{display:block}",
            ".x{display:none}:host([open]) .z{display:block}",
            ".x{display:none}::slotted(.x){display:block}",
            ".x{display:none}.x::before{display:block}",
            ".x{display:none}.y:hover .x{display:block}",
            ".x{display:none}:is(.a, .y) .z{display:block}",
            ".x{display:none}:host([open]) .x{opacity:1}",
            ".x{display:none!important}:host([open]) .x{display:block}",
        ] {
            check(&component(css, "<p class=x>HIDDEN</p><p>SHOWN</p>", ""));
        }
    }

    #[test]
    fn what_has_no_box_cannot_be_cut_off() {
        let cut = ".x{max-height:0;overflow:hidden}";
        let block = ".x{max-height:0;overflow:hidden;display:block}";
        for (css, shown) in [
            (cut, "<slot class=x>SHOWN</slot>"),
            (".x{opacity:0}", "<slot class=x>SHOWN</slot>"),
            (cut, "<y-z class=x>SHOWN</y-z>"),
        ] {
            check(&component(css, shown, ""));
        }
        for (css, hidden) in [
            (block, "<slot class=x>HIDDEN</slot>"),
            (".x{visibility:hidden}", "<slot class=x>HIDDEN</slot>"),
            (block, "<y-z class=x>HIDDEN</y-z>"),
            (".x{opacity:0}", "<y-z class=x>HIDDEN</y-z>"),
            (cut, "<div class=x>HIDDEN</div>"),
        ] {
            check(&component(css, &format!("{hidden}<p>SHOWN</p>"), ""));
        }
    }

    #[test]
    fn panels_that_a_component_closes_can_be_revealed() {
        let panel = "<button aria-controls=q aria-expanded=false>More</button>\
                     <div id=q class=x>HIDDEN</div>";
        let body = component(".x{display:none}", panel, "");
        check(&body);
        let text = read(&body, ExtractionScope::Clean, RevealPolicy::All);
        assert!(text.contains("HIDDEN"), "{text}");
    }

    #[test]
    fn components_do_not_make_pages_deeper_than_the_limit() {
        for hidden in ["", " class=x"] {
            let mut body = "<p>HIDDEN</p>".to_owned();
            for _ in 0..20 {
                let (open, close) = ("<div>".repeat(300), "</div>".repeat(300));
                let inside = format!("{open}<div{hidden}><slot></slot></div>{close}");
                body = component(".x{display:none}", &inside, &body);
            }
            let page = crate::extract::dom::ParsedHtml::parse(&body);
            let deepest = page.html().elements().map(|(e, _)| e.ancestors().count());
            assert!(deepest.max().unwrap() <= 512);
            if hidden.is_empty() {
                body = body.replace("HIDDEN", "SHOWN");
            }
            check(&body);
        }
    }
}

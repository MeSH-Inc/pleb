//! Project a bounded subset of presentation MathML already parsed by html5ever.
//! Unsupported expressions never become a concatenation of unrelated symbols
//! or inherit the contents of an arbitrary semantics annotation.
use super::{has_class_token, is_math_container};
use crate::extract::html_tree::{Node, NodeId, NodeRef};
use std::collections::HashMap;

const MAX_DEPTH: usize = 24;
const MAX_NODES: usize = 1024;
const MAX_BYTES: usize = 16 * 1024;
const MAX_EQUATIONS: usize = 4096;
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub(in crate::extract) const OMITTED: &str = "[unsupported MathML]";

pub(super) fn collect(root: NodeRef<'_>, formulas: &mut HashMap<NodeId, String>) -> bool {
    let mut remaining = MAX_DOCUMENT_BYTES;
    let mut partial = false;
    let mut count = 0;
    for (node, element) in root.elements().filter(|(_, el)| el.name() == "math") {
        count += 1;
        if count > MAX_EQUATIONS || remaining == 0 {
            return true;
        }
        let mut bytes = MAX_BYTES;
        let mut visits = MAX_NODES;
        if !node.descendants().all(|n| {
            visits = match visits.checked_sub(1) {
                Some(n) => n,
                None => return false,
            };
            if let Node::Text(text) = n.value() {
                bytes = match bytes.checked_sub(text.len()) {
                    Some(n) => n,
                    None => return false,
                };
            }
            true
        }) {
            partial = true;
            continue;
        }
        let generated = has_class_token(element, "ltx_Math")
            || node.ancestors().take(4).any(|n| {
                n.value()
                    .as_element()
                    .is_some_and(|el| el.name() != "math" && is_math_container(el))
            });
        let Some(formula) = project(node, generated)
            .filter(|s| !s.is_empty() && s.len() <= MAX_BYTES.min(remaining))
        else {
            partial = true;
            continue;
        };
        remaining -= formula.len();
        formulas.insert(node.id(), formula);
    }
    partial
}

fn children(node: NodeRef<'_>) -> Option<Vec<NodeRef<'_>>> {
    let mut out = Vec::new();
    for n in node.children() {
        match n.value() {
            Node::Element(_) => out.push(n),
            Node::Comment(_) => {}
            Node::Text(t) if t.trim().is_empty() => {}
            _ => return None,
        }
    }
    Some(out)
}

fn tag(node: NodeRef<'_>) -> &str {
    node.value().as_element().expect("child element").name()
}

fn project(node: NodeRef<'_>, generated: bool) -> Option<String> {
    let mut content = children(node)?;
    let semantics = content.len() == 1 && tag(content[0]) == "semantics";
    if semantics {
        content = children(content[0])?;
    }
    let split = content
        .iter()
        .position(|n| matches!(tag(*n), "annotation" | "annotation-xml"))
        .unwrap_or(content.len());
    let (visible, annotations) = content.split_at(split);
    if (semantics && visible.len() > 1)
        || annotations
            .iter()
            .any(|n| !matches!(tag(*n), "annotation" | "annotation-xml"))
    {
        return None;
    }
    // Some generators publish only a placeholder in their accessibility
    // tree. Their authored TeX is the source, as in annotation-only markup.
    if generated || visible.is_empty() {
        let mut tex = None;
        for &n in annotations {
            let element = n.value().as_element()?;
            if tag(n) == "annotation"
                && element.attr("encoding").is_some_and(|e| {
                    super::eq_any_ci(e, &["application/x-tex", "application/x-latex"])
                })
            {
                if n.child_elements().next().is_some() {
                    return None;
                }
                let text = super::node_raw_text(n);
                let text = text.trim();
                if text.is_empty() || tex.as_deref().is_some_and(|t| t != text) {
                    return None;
                }
                tex = Some(text.to_owned());
            }
        }
        if tex.is_some() || visible.is_empty() {
            return tex;
        }
    }
    render_row(visible, 0)
}

fn render_row(nodes: &[NodeRef<'_>], depth: usize) -> Option<String> {
    if let [left, table, right] = nodes {
        if tag(*left) == "mo" && tag(*right) == "mo" && tag(*table) == "mtable" {
            let environment = match (token(*left)?.as_str(), token(*right)?.as_str()) {
                ("(", ")") => "pmatrix",
                ("[", "]") => "bmatrix",
                ("|", "|") => "vmatrix",
                _ => return None,
            };
            return matrix(*table, depth + 1, environment);
        }
    }
    if nodes.is_empty() {
        return None;
    }
    let mut out = String::new();
    for &node in nodes {
        out.push_str(&render(node, depth + 1)?);
        if out.len() > MAX_BYTES {
            return None;
        }
    }
    Some(out)
}

fn token(node: NodeRef<'_>) -> Option<String> {
    if node.child_elements().next().is_some() {
        return None;
    }
    let raw = super::node_raw_text(node);
    let value = raw.trim();
    if value.is_empty() || value.len() > 256 {
        return None;
    }
    match tag(node) {
        "mn" if value.chars().all(|c| c.is_numeric() || c == '.') => Some(value.into()),
        "mi" if value.chars().all(char::is_alphanumeric) => {
            if value.chars().nth(1).is_none() {
                Some(value.into())
            } else {
                Some(format!(r"\mathrm{{{value}}}"))
            }
        }
        "mo" => Some(
            match value {
                "−" => "-",
                "×" => r"\times ",
                "÷" => r"\div ",
                "⋅" | "·" => r"\cdot ",
                "≤" => r"\le ",
                "≥" => r"\ge ",
                "≠" => r"\ne ",
                "±" => r"\pm ",
                "∈" => r"\in ",
                "∑" => r"\sum ",
                "∏" => r"\prod ",
                "∫" => r"\int ",
                "+" | "-" | "=" | "*" | "/" | "(" | ")" | "[" | "]" | "|" | "," | "." | ":"
                | "<" | ">" => value,
                _ => return None,
            }
            .to_owned(),
        ),
        _ => None,
    }
}

fn script(s: String) -> String {
    if s.chars().count() == 1 {
        s
    } else {
        format!("{{{s}}}")
    }
}

fn render(node: NodeRef<'_>, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    match tag(node) {
        "mi" | "mn" | "mo" => return token(node),
        "mtable" => return matrix(node, depth, "matrix"),
        _ => {}
    }
    let cs = children(node)?;
    let expr = |n: &NodeRef<'_>| render(*n, depth + 1);
    let out = match (tag(node), cs.as_slice()) {
        ("mrow", _) => render_row(&cs, depth)?,
        ("mfrac", [a, b])
            if node.value().as_element()?.attr("linethickness").is_none()
                && node.value().as_element()?.attr("bevelled").is_none() =>
        {
            format!(r"\frac{{{}}}{{{}}}", expr(a)?, expr(b)?)
        }
        ("msqrt", _) => format!(r"\sqrt{{{}}}", render_row(&cs, depth)?),
        ("mroot", [base, degree]) => format!(r"\sqrt[{}]{{{}}}", expr(degree)?, expr(base)?),
        ("msup", [base, e]) => format!("{}^{}", script(expr(base)?), script(expr(e)?)),
        ("msub", [base, s]) => format!("{}_{}", script(expr(base)?), script(expr(s)?)),
        ("msubsup", [base, s, e]) => format!(
            "{}_{}^{}",
            script(expr(base)?),
            script(expr(s)?),
            script(expr(e)?)
        ),
        _ => return None,
    };
    (out.len() <= MAX_BYTES).then_some(out)
}

fn matrix(node: NodeRef<'_>, depth: usize, env: &str) -> Option<String> {
    if depth > MAX_DEPTH || node.value().as_element()?.attr("columnlines").is_some() {
        return None;
    }
    let mut width = None;
    let mut rows = Vec::new();
    for tr in children(node)? {
        if tag(tr) != "mtr" {
            return None;
        }
        let mut cells = Vec::new();
        for td in children(tr)? {
            let element = td.value().as_element()?;
            if tag(td) != "mtd"
                || element.attr("rowspan").is_some()
                || element.attr("columnspan").is_some()
            {
                return None;
            }
            cells.push(render_row(&children(td)?, depth + 2)?);
        }
        if cells.is_empty() || width.is_some_and(|w| w != cells.len()) {
            return None;
        }
        width = Some(cells.len());
        rows.push(cells.join(" & "));
    }
    if rows.is_empty() {
        return None;
    }
    Some(format!(
        r"\begin{{{env}}} {} \end{{{env}}}",
        rows.join(r" \\ ")
    ))
}

#[cfg(test)]
mod tests {
    use crate::extract::{extract_document_bytes, ExtractOptions, ExtractedDocument, OutputFormat};
    use url::Url;

    fn extract(math: &str, options: &ExtractOptions) -> ExtractedDocument {
        let html = format!("<article><p>Before <math>{math}</math> afterwards.</p></article>");
        extract_document_bytes(
            html.as_bytes(),
            &Url::parse("https://example.org/").unwrap(),
            Some("text/html"),
            options,
        )
        .unwrap()
    }

    #[test]
    fn scripts_radicals_and_matrix_rows_use_the_presentation_tree() {
        for (expression, expected) in [
            ("<msubsup><mi>x</mi><mi>i</mi><mn>2</mn></msubsup>","x_i^2"),
            ("<mroot><mi>z</mi><mn>3</mn></mroot>",r"\sqrt[3]{z}"),
            ("<msqrt><msup><mi>a</mi><mn>10</mn></msup></msqrt>",r"\sqrt{a^{10}}"),
            ("<mrow><mo>(</mo><mtable><mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr><mtr><mtd><mi>c</mi></mtd><mtd><mi>d</mi></mtd></mtr></mtable><mo>)</mo></mrow>",r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"),
            (r#"<semantics><mfrac><mi>x</mi><mi>y</mi></mfrac><annotation encoding="application/x-tex">fake</annotation></semantics>"#,r"\frac{x}{y}"),
        ] {
            for format in [OutputFormat::Markdown,OutputFormat::Text] {
                let doc = extract(expression,&ExtractOptions {format,..Default::default()});
                assert!(doc.content.contains(expected),"{} != {expected}",doc.content);
                assert!(!doc.content.contains("fake"));
                assert!(doc.content.contains("Before") && doc.content.contains("afterwards."));
                assert!(!doc.is_source_incomplete());
            }
        }
    }

    #[test]
    fn unknown_expressions_do_not_create_a_false_formula_or_false_absence() {
        let deep = format!("{}<mi>x</mi>{}", "<mrow>".repeat(96), "</mrow>".repeat(96));
        let huge = format!("<mrow>{}</mrow>", "<mi>x</mi>".repeat(1500));
        let long = format!("<mi>{}</mi>", "a".repeat(super::MAX_BYTES + 1));
        for bad in [
            "<mtable><mtr><mtd><mi>x</mi></mtd></mtr><mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr></mtable>",
            "<mfrac><mi>x</mi></mfrac>",
            "<mfrac linethickness='0'><mi>x</mi><mi>y</mi></mfrac>",
            "<mi>\\bad</mi>",
            r#"<semantics><maction><mi>x</mi><mi>y</mi></maction><annotation encoding="application/x-tex">fake</annotation></semantics>"#,
            &deep, &huge, &long,
        ] {
            let doc = extract(bad,&ExtractOptions::default());
            assert!(doc.is_source_incomplete(),"{}",doc.content);
            for expected in ["Before",super::OMITTED,"afterwards."] {
                assert!(doc.content.contains(expected),"{}",doc.content);
            }
            assert!(!doc.content.contains("fake"));
            let found = extract(bad,&ExtractOptions {find:Some("unmentioned".into()),..Default::default()}).find_result.unwrap();
            assert!(!found.complete && !found.certified_absent);
        }
    }
}

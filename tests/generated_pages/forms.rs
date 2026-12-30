//! Things that have a form of their own: formulas, grids, code, diagrams, and pages that a script puts together.
//!
//! Each starts from one that is right. Then come all pairs of changes that matter to a rule.

type Change = (&'static str, &'static str);

/// `{200}` in a change is so many letters.
fn varied(base: &str, changes: &[Change], cases: &mut Vec<String>) {
    let spelled = |text: &str| {
        let (before, rest) = text.split_once('{')?;
        let (size, after) = rest.split_once('}')?;
        Some(format!("{before}{}{after}", "b".repeat(size.parse().ok()?)))
    };
    let apply = |text: &str, (from, to): &Change| {
        text.replacen(from, &spelled(to).unwrap_or(to.to_string()), 1)
    };
    assert!(
        changes.iter().all(|(from, _)| base.contains(from)),
        "{base}"
    );
    cases.push(base.to_owned());
    for first in changes {
        let one = apply(base, first);
        cases.push(one.clone());
        // The same change again is for the second one of a kind.
        cases.extend(changes.iter().map(|second| apply(&one, second)));
    }
}

const SIGNS: &[&str] = &[
    "−",
    "×",
    "÷",
    "⋅",
    "·",
    "≤",
    "≥",
    "≠",
    "±",
    "∈",
    "∑",
    "∏",
    "∫",
    "+",
    "-",
    "=",
    "*",
    "/",
    "(",
    ")",
    "[",
    "]",
    "|",
    ",",
    ".",
    ":",
    "&lt;",
    ">",
    "{",
    "}",
    "∞",
    "x",
    "y",
    "é",
    "日",
    "²",
    "½",
    "٣",
    "sin",
    "1",
    "12",
    "1.5",
    "1,5",
    "a1",
    "1a",
    "",
    " ",
    " x ",
    "x y",
    "\u{2062}",
    "\u{a0}",
    "+-",
    "<b>x</b>",
    "<!--x-->y",
    "x<!--y-->",
];

pub fn formulas() -> Vec<String> {
    let mut cases = Vec::new();
    let mut math = |inner: String| cases.push(format!("<p>a <math>{inner}</math> b"));
    for sign in SIGNS {
        for tag in [
            "mi",
            "mn",
            "mo",
            "mtext",
            "ms",
            "mspace",
            "mrow",
            "annotation",
        ] {
            math(format!("<{tag}>{sign}</{tag}>"));
            math(format!(
                "<msup><{tag}>{sign}</{tag}><{tag}>{sign}</{tag}></msup>"
            ));
        }
        math(sign.to_string());
        for other in SIGNS {
            math(format!(
                "<mo>{sign}</mo><mtable><mtr><mtd><mi>a</mi></mtd></mtr></mtable><mo>{other}</mo>"
            ));
        }
    }
    let parts = [
        "<mi>a</mi>",
        "<mn>12</mn>",
        "<mrow><mi>b</mi><mo>+</mo></mrow>",
        "<mrow></mrow>",
        "<mi></mi>",
        " ",
        "x",
        "<!--x-->",
    ];
    for tag in [
        "mrow",
        "msqrt",
        "mfrac",
        "mroot",
        "msup",
        "msub",
        "msubsup",
        "mover",
        "munder",
        "mstyle",
        "mtable",
        "mtr",
        "semantics",
        "mfenced",
        "mfrac linethickness=0",
        "mfrac bevelled",
        "mpadded",
    ] {
        let end = tag.split(' ').next().unwrap();
        math(format!("<{tag}></{end}>"));
        for a in parts {
            for b in parts {
                math(format!("<{tag}>{a}{b}</{end}>"));
                for c in parts {
                    math(format!("<{tag}>{a}{b}{c}</{end}><mi>z</mi>"));
                }
            }
        }
        for count in [15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26] {
            let second = if ["mrow", "msqrt"].contains(&end) {
                ""
            } else {
                "<mi>x</mi>"
            };
            math(format!(
                "{}<mi>y</mi>{}",
                format!("<{tag}>").repeat(count),
                format!("{second}</{end}>").repeat(count)
            ));
        }
    }
    for count in 0..14 {
        let deep = "<mtable><mtr><mtd>".repeat(count)
            + "<mi>x</mi>"
            + &"</mtd></mtr></mtable>".repeat(count);
        math(deep.clone());
        math(format!("<mrow>{deep}</mrow>"));
    }
    for size in [255, 256, 257] {
        math(format!("<mi>{}</mi>", "x".repeat(size)));
        math(format!("<mn>{}</mn>", "1".repeat(size)));
        math(format!("<mi> {} </mi>", "é".repeat(size / 2)));
    }
    // So many formulas and so much TeX are read.
    for count in 4095..=4097 {
        cases.push("<math><mi>x</mi></math>".repeat(count));
    }
    for (size, count) in [
        (16384, 63),
        (16384, 64),
        (16384, 65),
        (16383, 64),
        (16383, 65),
        (16000, 66),
    ] {
        let tex = format!("<math><semantics><annotation encoding=application/x-tex>{}</annotation></semantics></math>", "x".repeat(size));
        cases.push(format!(
            "{}<math><mi>y</mi></math><math><mi>long</mi></math>",
            tex.repeat(count)
        ));
    }
    let mut math = |inner: String| cases.push(format!("<p>a <math>{inner}</math> b"));
    // With the white space and the formula itself, these are around 1024 nodes and 16 KiB.
    for count in 339..344 {
        math("<mi>x</mi> ".repeat(count));
        math("<mi>x</mi>".repeat(count + 171));
    }
    for size in 16379..16388 {
        math(format!(
            "<semantics><annotation encoding=application/x-tex>{}</annotation></semantics>",
            "x".repeat(size)
        ));
    }
    for size in [5450, 5460, 5461, 5462, 5470] {
        math(format!(
            "<mi>x</mi><!--{0}--><mo>≤</mo><mtext></mtext>{1}",
            "x".repeat(size),
            " ".repeat(size)
        ));
    }
    for count in 238..243 {
        // Short signs with long names get past the limit for what is written.
        let row = "<mo>×</mo><mo>÷</mo>".repeat(count);
        math(format!("<mrow>{row}</mrow><mrow>{row}</mrow>"));
    }
    let rows = |cases: &mut Vec<String>, kind: &str| {
        varied(
            &format!("a <math><mtable><mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr><mtr><mtd><mn>1</mn></mtd><mtd><mn>2</mn></mtd></mtr></mtable></math>{kind}"),
            &[
                ("<mtd><mi>b", "<mtd rowspan=2><mi>b"), ("<mtd><mi>b", "<mtd columnspan=1><mi>b"), ("<mtd><mi>b", "<mtd>x<mi>b"),
                ("<mtd><mi>b", "<mi><mi>b"), ("<mtr>", "<mtr>x"), ("<mtr>", "<mlabeledtr>"), ("<mtable>", "<mtable columnlines=solid>"),
                ("<mtable>", "<mtable> "), ("<mtable>", "<mtable>x"), ("<mtd><mi>b</mi></mtd>", ""), ("<mtd><mn>2</mn></mtd>", ""),
                ("<mtd><mn>2</mn></mtd>", "<mtd><mn>2</mn></mtd><mtd><mn>3</mn></mtd>"), ("<mn>1</mn>", ""), ("<mn>1</mn>", "<mtext>1</mtext>"),
                ("<mtr><mtd><mn>1</mn></mtd><mtd><mn>2</mn></mtd></mtr>", ""), ("<mtr><mtd><mn>1</mn></mtd><mtd><mn>2</mn></mtd></mtr>", "<mtr></mtr>"),
                ("<math>", "<math><mo>(</mo>"), ("</math>", "<mo>)</mo></math>"), ("<math>", "<math display=block>"), ("<math>", "<math><mo>|</mo>"),
                ("</math>", "<mo>|</mo></math>"),
            ],
            cases,
        );
    };
    rows(&mut cases, "");
    // Formulas that were made from TeX, which may be there as well.
    let changes: &[Change] = &[
        ("<div>", "<div class=katex>"),
        ("<div>", "<div class='x MathJax'>"),
        ("<div>", "<mjx-container>"),
        ("<i>", "<i class=katex-mathml>"),
        ("<b>", "<b class=katex>"),
        ("<b>", "<b class=katexx>"),
        ("<u>", "<u class=mjx-container>"),
        ("<s>", "<s class=katex>"),
        ("<math>", "<math class=ltx_Math>"),
        ("<math>", "<math class=katex>"),
        ("<math>", "<math aria-hidden=true>"),
        ("<math>", "<math alttext=q>"),
        ("<semantics>", ""),
        ("<semantics>", "<semantics>x"),
        ("<semantics>", "<semantics><!--x--> "),
        ("<mi>x</mi>", ""),
        ("<mi>x</mi>", "<mi>x</mi><mi>y</mi>"),
        ("<mi>x</mi>", "<mrow><mi>x</mi><mtext>y</mtext></mrow>"),
        ("application/x-tex", "application/x-latex"),
        ("application/x-tex", "APPLICATION/X-TEX"),
        ("application/x-tex", "text/plain"),
        ("encoding=application/x-tex", ""),
        ("\\frac12", ""),
        (">\\frac", "><b>q</b>\\frac"),
        (">\\frac", "> \\frac"),
        ("<annotation ", "<annotation-xml "),
        (
            "</semantics>",
            "<annotation encoding=application/x-tex>y</annotation></semantics>",
        ),
        (
            "</semantics>",
            "<annotation encoding=application/x-tex>\\frac12</annotation></semantics>",
        ),
        ("</semantics>", "<mi>y</mi></semantics>"),
        (
            "</semantics>",
            "<annotation encoding=application/x-tex> </annotation></semantics>",
        ),
        ("</semantics>", "</semantics><mi>z</mi>"),
        ("</math>", "</math><math><mi>w</mi></math>"),
        ("</math>", "</math><span aria-hidden=true>x</span>"),
    ];
    let base = "a <u><s><div><i><b><math><semantics><mi>x</mi><annotation encoding=application/x-tex>\\frac12</annotation></semantics></math></b></i></div></s></u> b";
    varied(base, changes, &mut cases);
    varied(
        &base.replace("<div>", "<div hidden>"),
        &changes[4..],
        &mut cases,
    );
    cases
}

pub fn grids() -> Vec<String> {
    let mut cases = Vec::new();
    varied(
        "<div role=table>\n<div role=rowgroup><div role=row><b role=columnheader>A</b><b role=columnheader>B</b></div></div>\
         <div role=row><i role=cell>1</i><i role=cell>2</i></div><div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div></div>x",
        &[
            ("role=table", "role=grid"), ("role=table", "role=treegrid"), ("role=table", "role=presentation"), ("role=table>", "role=table>x"),
            ("role=rowgroup", ""), ("role=rowgroup", "role=presentation"), ("role=rowgroup", "role=x"), ("role=rowgroup", "role=rowgroup hidden"),
            ("role=rowgroup>", "role=rowgroup>x"), ("role=row>", "role=row>x"), ("role=row>", "role=row aria-colindex=2>"),
            ("role=row>", "role=row aria-colindex=1>"), ("role=row><i", "role=row aria-colindex=2><i"), ("role=row><i", "role=x><i"),
            ("role=row><i", "><i"), ("role=row><i", "role=row><b>x</b><i"), ("role=row><i", "role=row><div role=none><i"),
            ("role=columnheader>B", "role=cell>B"), ("role=columnheader>A", "role=cell>A"), ("role=columnheader>B", "role=columnheader colspan=2>B"),
            ("role=cell>1", "role=gridcell>1"), ("role=cell>1", "role=rowheader>1"), ("role=cell>1", "role=cell scope=row>1"),
            ("role=cell>1", "role=cell aria-colindex=1>1"), ("role=cell>1", "role=cell aria-colindex=2>1"), ("role=cell>1", "role=cell aria-colindex=' 1 '>1"),
            ("role=cell>1", "role=cell aria-colindex=x>1"), ("role=cell>1", "role=cell aria-colspan=1>1"), ("role=cell>1", "role=cell aria-rowspan=2>1"),
            ("role=cell>1", "role=cell rowspan=2>1"), ("role=cell>1", "role=cell colspan=1>1"), ("role=cell>1", ">1"), ("role=cell>1", "role=cell hidden>1"),
            (">1<", ">{200}<"), (">1<", ">{201}<"), (">1<", "><ul><li>1</ul><"), (">1<", "><h3>1</h3><"), (">1<", "><s role=heading>1</s><"),
            (">1<", "><s role=list>1</s><"), (">1<", "><s role=grid>1</s><"), (">1<", "><s data-grid>1</s><"), (">1<", "><table><tr><td>1</table><"),
            (">1<", "><svg aria-label=yes></svg><"), (">1<", "><"), (">2<", "><s hidden>2</s><"), (">2<", "><button>2</button><"),
            ("<i role=cell>2</i>", ""), ("<i role=cell>1</i><i role=cell>2</i>", "<i role=cell>A</i>"),
            ("<i role=cell>1</i><i role=cell>2</i>", "<i role=cell><s role=combobox>A</s></i>"),
            ("<i role=cell>1</i><i role=cell>2</i>", "<i role=cell><s role=combobox>C</s></i>"),
            ("<svg width=9 aria-label=yes></svg></i><i role=cell>4</i>", "<s role=combobox>B</s></i>"),
            ("<div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div>", ""), ("<div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div>", "<h3><span>Part</span></h3>"),
            ("<div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div>", "<h3>Part</h3>"), ("<div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div>", "<div><h3><span>Part</span><a>x</a></h3></div>"),
            ("<div role=row><i role=cell><svg width=9 aria-label=yes></svg></i><i role=cell>4</i></div>", "<h3><span>Part</span><i>x</i></h3>"),
        ],
        &mut cases,
    );
    for width in 1..=14 {
        for (first, other) in [("columnheader", "cell"), ("cell", "cell")] {
            let row = |role: &str| {
                format!(
                    "<div role=row>{}</div>",
                    format!("<i role={role}>1</i>").repeat(width)
                )
            };
            cases.push(format!(
                "<div role=table>{}{}</div>",
                row(first),
                row(other)
            ));
        }
    }
    for span in [
        "0",
        "1",
        "2",
        "31",
        "32",
        "33",
        "+2",
        "-2",
        " 2 ",
        "2x",
        "2.0",
        "0x2",
        "",
        "+",
        "4294967295",
        "4294967296",
        "18446744073709551614",
        "18446744073709551615",
        "18446744073709551616",
        "18446744073709551625",
        "99999999999999999999",
        "0000000000000000000000002",
        "٢",
    ] {
        cases.push(format!(
            "<table><tr><th>A</th><th>B</th><th>C</th></tr><tr><td colspan='{span}'>1</td><td>2</td></tr><tr><td rowspan='{span}'>3</td><td>4</td></tr><tr><td>5</td></tr></table>\
             <table><tr><td>a</td><td><table><tr><td colspan='{span}'></td><td>x</td></tr><tr><td></td><td></td><td>y</td></tr></table></td></tr></table>"
        ));
        cases.push(format!(
            "<div role=table><div role=row aria-colindex='{span}'><i role=cell>a</i><i role=cell aria-colindex='{span}'>b</i></div><div role=row>\
             <i role=cell aria-colindex='{span}'>c</i><i role=cell><svg width=9 aria-label=yes></svg></i></div></div>\
             <pre class=line-numbers><code><a href='#{span}'>1</a><a href=#2>2</a></code></pre><pre>x</pre><pre class=line-numbers><code><i id='{span}'>1</i><i id=2>2</i></code></pre><pre>x</pre>"
        ));
    }
    varied(
        "<div data-grid><div data-grid-cell>R1</div><div data-grid-cell data-column=a>1</div><div data-grid-cell data-column=b>2</div>\
         <div data-grid-cell>R2</div><div data-grid-cell data-column=a>3</div><div data-grid-cell data-column=b><svg class=check></svg></div></div>x",
        &[
            ("data-grid>", "data-grid role=x>"), ("data-grid>", "data-grid>x"), ("data-grid>", "data-grid><!--x-->"), ("data-grid>", "data-grid><i>x</i>"),
            ("data-grid>", "data-grid><i aria-hidden=true>x</i>"), ("data-grid>", "data-grid><div data-grid-cell data-column=a>1</div>"),
            ("R1", ""), ("R1", "<h3>R1</h3>"), ("R1", "{200}"), ("R1", "{201}"), ("data-column=a>1", "data-plan=a>1"), ("data-column=b>2", "data-plan=b>2"),
            ("data-column=a>1", "aria-colindex=a>1"), ("data-column=a>1", "data-column=b>1"), ("data-column=a>3", "data-column=c>3"),
            ("data-column=a>3", "data-column=' a '>3"), ("data-column=a>1", "data-column>1"), ("data-column=a>1", "data-column={48}>1"),
            ("data-column=a>1", "data-column={49}>1"), ("data-column=a>3", "data-column={48}>3"), ("data-column=a>1", "data-column='a b-c_d.é'>1"),
            ("data-column=a>3", "data-column='a b-c_d.é'>3"), ("data-column=a>1", "data-column=a+b>1"), ("data-column=a>3", "data-column=a+b>3"),
            ("<div data-grid-cell data-column=a>3</div>", ""), ("<div data-grid-cell data-column=b>2</div>", ""),
            ("<div data-grid-cell data-column=b>2</div>", "<div data-grid-cell data-column=b>2</div><div data-grid-cell data-column=c>5</div>"),
            ("<div data-grid-cell>R2</div>", "<!--x-->"), ("<div data-grid-cell>R2</div><div data-grid-cell data-column=a>3</div><div data-grid-cell data-column=b><svg class=check></svg></div>", ""),
            ("class=check", "class=cross"), ("class=check", "class='x check'"), ("class=check", "aria-label=yes"), ("class=check", "aria-label=No"),
            ("class=check", "aria-label='Not included'"), ("class=check", "title=minus"), ("class=check", "data-icon=tick"), ("class=check", "data-state=x"),
            ("class=check", "aria-hidden=true"), ("class=check", "role=presentation"), ("class=check", "class=icon-minus aria-label=' '"),
        ],
        &mut cases,
    );
    for width in 1..=10 {
        let row: String = (0..width)
            .map(|n| format!("<div data-grid-cell data-plan=c{n}>{n}</div>"))
            .collect();
        let row = format!("<div data-grid-cell>R</div>{row}");
        cases.push(format!("<div data-grid>{row}</div>"));
        cases.push(format!("<div data-grid>{row}{row}</div>"));
    }
    varied(
        "<label for=m>Select plan</label><select id=m><option>A</option><option>B</option></select><div class='hidden lg:grid'>\
         <div class=grid><div>A</div><div>B</div></div><div class=grid><h3>P</h3><div class='grid grid-cols-3'><div>r</div><div><svg></svg></div>\
         <div>x</div></div><div class='grid grid-cols-3'><div>s</div><div>y</div><div><svg aria-label=yes></svg></div></div></div></div>",
        &[
            ("Select plan", "Plans"), ("Select plan", "a-PLAN."), ("Select plan", "<b>plan</b>"), ("Select plan", ""), ("for=m", "for=n"), ("for=m", ""),
            ("id=m", "id=n"), ("<option>B</option>", ""), ("<option>B</option>", "<option>C</option>"), ("<option>B</option>", "<optgroup><option>B</option></optgroup>"),
            ("hidden lg:grid", "lg:grid"), ("hidden lg:grid", "hidden lg:block"), ("hidden lg:grid", "hidden sm:grid x"), ("class=grid><div>A", "><div>A"),
            ("<div>A</div>", "<div><b>A</b></div>"), ("<div>A</div>", "<div><b><i>A</i></b></div>"), ("<div>A</div>", "<div></div>"), ("<div>A</div>", "<h3>A</h3>"),
            ("<div>A</div>", "<div>Z</div>"), ("<div>B</div>", "<div>B</div><div>C</div>"), ("<h3>P</h3>", "<div><h3>P</h3></div>"),
            ("<h3>P</h3>", "<div><b><h3>P</h3></b></div>"), ("<h3>P</h3>", "P"), ("class=grid><h3>", "><h3>"), ("grid grid-cols-3", "grid-cols-3"),
            ("grid grid-cols-3", "grid"), ("grid grid-cols-3", "grid grid-cols-"), ("<div>r</div>", ""), ("<div>r</div>", "r"),
            ("<svg></svg>", "<svg aria-hidden=true></svg>"), ("<svg></svg>", "<svg></svg>x"), ("<svg></svg>", "<svg title=q></svg>"),
            ("<svg></svg>", "<b><i><svg></svg></i></b>"), ("<svg></svg>", "<b><i><s><svg></svg></s></i></b>"), ("<svg></svg>", "<a><svg></svg></a>"),
        ],
        &mut cases,
    );
    varied(
        "<table><thead><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td>1</td><td><svg aria-label=yes></svg></td></tr>\
         <tr><td>2</td><td><i role=img aria-label=no></i></td></tr></tbody></table>",
        &[
            ("aria-label=yes", ""), ("aria-label=yes", "title=q"), ("aria-label=yes", "data-icon=q"), ("aria-label=yes", "data-glyph=q data-icon"),
            ("aria-label=yes", "aria-hidden=true aria-label=yes"), ("aria-label=yes", "role=none aria-label=yes"), ("aria-label=yes", "role=button aria-label=yes"),
            ("aria-label=yes", "hidden aria-label=yes"), ("aria-label=yes", "aria-label={48}"), ("aria-label=yes", "aria-label={49}"), ("aria-label=yes", "style=opacity:0 aria-label=yes"),
            ("></svg>", "><title>t</title></svg>"), ("></svg>", "><title hidden>t</title></svg>"), ("></svg>", "><title> </title><title>t</title></svg>"),
            ("></svg>", "><text>t</text></svg>"), ("></svg>", "><text>·</text></svg>"), ("></svg>", "><g><text>t</text><text>u</text></g></svg>"),
            ("></svg>", "><defs><text>t</text></defs></svg>"), ("></svg>", "></svg><svg aria-label=yes></svg>"), ("></svg>", "></svg><svg aria-label=other></svg>"),
            ("></svg>", "></svg>\u{200b}\u{feff}"), ("></svg>", "></svg>\u{200c}"), ("></svg>", "></svg><b hidden>x</b>"), ("></svg>", "></svg><img src=x>"),
            ("></svg>", "></svg><b role=switch></b>"), ("></svg>", "></svg><button></button>"), ("<svg", "<a><svg"), ("<svg", "<b><i><svg"), ("<svg", "<b><i><s><svg"),
            ("role=img", "role=x"), ("role=img aria-label=no", "role=img"), ("></i>", ">x</i>"), ("></i>", "></i><i role=img aria-label=no></i>"),
            ("<td>1</td>", "<th scope=row>1</th>"), ("<td>1</td>", "<td rowspan=2>1</td>"), ("<td>1</td>", "<td colspan=2>1</td>"), ("<td>1</td>", ""),
            ("<td>1</td>", "<td><table><tr><td></table></td>"), ("<td>1</td>", "<td>1<br>2</td>"), ("<td>1</td>", "<td><p>1</p><p>2</p></td>"),
            ("<table>", "<table><caption>C</caption>"), ("<table>", "<table role=presentation>"), ("<thead>", ""), ("<th>A</th>", "<th></th>"),
            ("<tr><td>2", "<tr></tr><tr><td>2"), ("<tr><td>2", "<tr><td></td></tr><tr><td>2"),
        ],
        &mut cases,
    );
    cases
}

pub fn code() -> Vec<String> {
    let mut cases = Vec::new();
    // What code keeps of its white space, and what stands around it.
    varied(
        "<div>x</div><pre>  a\n    b\n\tc</pre><p> y</p><pre>  d</pre>",
        &[
            ("<div>x</div>", ""),
            ("<div>x</div>", "x "),
            ("<div>x</div>", "x<br> "),
            ("<div>x</div>", "<table><tr><td>x</td><td>"),
            (
                "<div>x</div>",
                "<span class=ltx_note><b class=ltx_note_content>x",
            ),
            ("  a", "a"),
            ("  a", "\n\n  a"),
            ("  a", "\u{a0} a"),
            ("  a", "\u{3000}a"),
            ("  a", "  <b>  a</b>"),
            ("  a", "<div>  a</div>"),
            ("  a", ""),
            ("  a", "   "),
            ("  a", "<br>  a"),
            ("  a", "<svg><text>t</text></svg>  a"),
            ("a\n", "a  \n"),
            ("a\n", "a\r\n"),
            ("a\n", "a\r"),
            ("a\n", "a\n\n\n"),
            ("a\n", "a\n  \n \n"),
            ("a\n", "a\u{c}\n\u{b}"),
            ("\tc", "\tc\n\n"),
            ("\tc", "\tc<br><br>"),
            ("\tc", ""),
            ("</pre><p>", "</pre>  z <p>"),
            ("</pre><p>", "</pre><br><p>"),
            ("</pre><p>", "</pre><pre></pre><p>"),
            ("</pre><p>", "</pre></b></span><p>"),
            ("<p> y</p>", ""),
            ("<p> y</p>", "<p> </p>"),
            ("<pre>", "<pre>\n"),
            ("<pre>", "<pre><pre>"),
            ("<pre>", "<b><pre>"),
            ("<pre>", "<ul><li><pre>"),
        ],
        &mut cases,
    );
    varied(
        "a<pre><code><span class=line>one</span><span class=line>two</span><br>three\n<div>four</div></code></pre>b",
        &[
            ("class=line>one", "class=code-line>one"), ("class=line>one", "class=x>one"), ("class=line>one", "class='x token-line'>one"),
            ("class=line>one", "class=cm-line>one"), ("class=line>one", "class=ec-line>one"), ("class=line>one", "class=hljs-ln-line>one"),
            ("class=line>one", "class=lines>one"), ("one", "one\n"), ("one", ""), ("one", "\none"), ("one", "one<br>"), ("one", "<br>"), ("one", "one\r\n"), ("one", "one<br><!--x-->"),
            ("</span><span", "</span>\n<span"), ("</span><span", "</span> <span"), ("</span><span", "</span><br><span"), ("<br>", ""), ("<br>", "<br><br>"),
            ("three\n", "three"), ("three\n", "\r\nthree"), ("<div>four</div>", "<p>four</p>five"), ("<div>four</div>", "<div></div><div>four</div>"),
            ("<div>four</div>", "<table><tr><td>4<tr><td>5</table>"), ("<div>four</div>", "<ol><li>4<li>5</ol>"), ("<div>four</div>", "<div><div>4</div></div>5"),
            ("two", "<b class=lineno>2</b>two"), ("two", "<script>x</script>two"), ("two", "<button>copy</button>two"), ("two", "<i role=button>copy</i>two"),
            ("<pre>", "<pre>\n"), ("<pre>", "<pre>  \n"), ("</pre>", "\n\n</pre>"), ("<code>", ""), ("<pre>", "<pre><pre>"), ("<pre>", "<p>x<pre>"), ("</code>", "</code>x"),
        ],
        &mut cases,
    );
    varied(
        "<table class=highlight><tr><td class=gutter><pre>1\n2\n3</pre></td><td class=code><pre>x\ny\nz</pre></td></tr></table>",
        &[
            ("class=highlight", ""), ("class=gutter", ""), ("class=gutter", "class=linenos"), ("class=gutter", "class=hljs-ln-numbers"), ("class=gutter", "class=blob-num"),
            ("class=gutter", "data-line-number=1"), ("class=gutter", "class=x"), ("1\n2\n3", "1\n2\n4"), ("1\n2\n3", "1 2 3"), ("1\n2\n3", "5\n6\n7"), ("1\n2\n3", "1"),
            ("1\n2\n3", "<a href=#1>1</a>\n<a href=#2>2</a>\n<a href=#3>3</a>"), ("1\n2\n3", "<i>1</i><i>2</i><i>3</i>"), ("1\n2\n3", "1\n2\n3\n4"), ("1\n2\n3", "0\n1\n2"),
            ("1\n2\n3", "01\n02\n03"), ("1\n2\n3", "1.\n2.\n3."), ("1\n2\n3", ""), ("<pre>1", "<pre class=line-numbers>1"), ("<pre>1", "<pre class=lineno>1"), ("<pre>1", "<pre aria-hidden=true>1"),
            ("x\ny\nz", "x"), ("x\ny\nz", ""), ("x\ny\nz", "1\n2\n3"), ("<table", "<table><tr><th>n</th></tr></table><table"), ("<tr>", "<tr><th>a</th><th>b</th></tr><tr>"),
            ("class=code", ""), ("<td class=code>", "<td class=code>x"), ("<table", "<figure class=highlight><table"),
        ],
        &mut cases,
    );
    varied(
        "<div class='line-numbers'><span>1</span><span>2</span><span>3</span></div><pre><code>x\ny\nz</code></pre>",
        &[
            ("line-numbers", "line-numbers-rows"), ("line-numbers", "gutter"), ("line-numbers", "x"), ("<div", "<pre"), ("</div>", "</pre>"), ("<span>1", "<a href=#L1>1"), ("<span>1", "<a id=1 href=/1>1"),
            ("<span>3", "<span>4"), ("<span>3</span>", ""), ("</div>", "</div>x"), ("</div>", "</div> <!--x-->"), ("<pre>", "<p>x</p><pre>"), ("<span>1", "1<span>"), ("<code>", "<code class=x>"),
        ],
        &mut cases,
    );
    varied(
        "<div class=tabbed-set><input type=radio name=t id=a><input type=radio name=t id=b><div class=tabbed-labels><label for=a>One</label><label for=b>Two</label></div>\
         <div class=tabbed-content><div class=tabbed-block>first</div><div class=tabbed-block>second</div></div></div>",
        &[
            ("tabbed-set", "x"), ("tabbed-set", "tabbed-set tabbed-alternate"), ("tabbed-labels", "x"), ("tabbed-content", "x"), ("tabbed-block", "x"), ("<label for=b>Two</label>", ""),
            ("<div class=tabbed-block>second</div>", ""), ("<div class=tabbed-block>second</div>", "<div class=tabbed-block></div><p>x</p>"), ("One", ""), ("first", ""), ("first", "<pre>x</pre>"),
            ("<label for=a>", "<label>"), ("<input type=radio name=t id=b>", ""), ("One", "<b>One</b> x"), ("<div class=tabbed-labels>", "<div class=tabbed-labels>x"),
        ],
        &mut cases,
    );
    cases
}

pub fn diagrams() -> Vec<String> {
    let mut cases = Vec::new();
    varied(
        "a<svg class=x width=100 height=100><g><text>one thing</text><text>two</text></g><foreignObject><div>three</div></foreignObject></svg>b",
        &[
            ("class=x", "class=icon"), ("class=x", "class=my-icon"), ("class=x", "class='x lucide-y'"), ("class=x", "class=fa-z"), ("class=x", "class=feather"), ("class=x", "class=icons"),
            ("class=x", "role=button"), ("class=x", "role=img"), ("class=x", "aria-label=L"), ("class=x", "aria-label='one  thing'"), ("class=x", "aria-label=' '"), ("class=x", "aria-hidden=true"),
            ("class=x", "hidden"), ("width=100", "width=63"), ("width=100", "width=63.5"), ("width=100", "width=63.4px"), ("width=100", "width=64"), ("height=100", "height=' 10 PX'"), ("height=100", "height=10%"),
            ("height=100", "height=1.2.3"), ("height=100", "height=99999999999"), ("height=100", "height=.5"), ("height=100", "height=."), ("height=100", ""),
            ("<g>", "<g><title>T</title>"), ("<g>", "<title>T</title><g>"), ("<g>", "<title hidden>T</title><g>"), ("<g>", "<desc>D</desc><g>"), ("<g>", "<g hidden>"), ("<g>", "<defs>"), ("<g>", "<symbol>"),
            ("<g>", "<clipPath>"), ("<g>", "<mask>"), ("<g>", "<g style=font-size:0>"), ("one thing", "one<tspan>thing</tspan>"), ("one thing", "one <tspan>thing</tspan>"), ("one thing", "{80}"),
            ("one thing", "{81}"), ("one thing", "x"), ("one thing", "→"), ("one thing", "two"), ("one thing", "four"), ("one thing", "ab"), ("one thing", "abc"), ("one thing", "abcd"), ("<text>one", "<text style=display:none>one"), ("<text>one", "<text visibility=hidden>one"),
            ("<text>one", "<text style=font-size:0>one"), ("<div>three", "<div style=font-size:0>three"), ("<div>three", "<div style=font-size:0><b style=font-size:12px>three</b>"),
            ("<div>three", "<div style=font-size:0><b style=font-size:2rem>three</b>"), ("<div>three", "<div style=font-size:0><b style=font-size:2em>three</b>"), ("<div>three", "<div style=font-size:0><b style='font-size:1Q!important'>three</b>"),
            ("<div>three", "<div style=font-size:0><b style=font-size:-2px>three</b>"), ("<div>three", "<div style=font-size:0><b style=font-size:x>three</b>"), ("<div>three", "<div>three<p>four<li>five"), ("<div>three", "<div>three<br>four"),
            ("</svg>", "<text>two</text></svg>"), ("</svg>", "<script>x</script><style>y</style></svg>"), ("a<svg", "<button>a<svg"), ("a<svg", "<a href=/x>a<svg"), ("a<svg", "<pre>a<svg"),
        ],
        &mut cases,
    );
    // Text in a diagram that something hides, by itself or by what is around it.
    let changes: &[Change] = &[
        ("<text>one", "<text class=hidden>one"),
        ("<text>one", "<text class=d-none>one"),
        ("<text>one", "<text class='hidden md:block'>one"),
        ("<text>one", "<text class=is-hidden>one"),
        ("<text>one", "<text class=tab-pane>one"),
        ("<text>one", "<text class='tab-pane active'>one"),
        ("<text>one", "<text class=sr-only>one"),
        ("<text>one", "<text class=shut>one"),
        ("<text>one", "<text class='hidden open'>one"),
        ("<text>one", "<text class='hidden version'>one"),
        ("<text>one", "<text class='go-Hidden version'>one"),
        ("<text>one", "<text class='hidden version' role=alert>one"),
        (
            "<text>one",
            "<text class='hidden version' aria-hidden=false>one",
        ),
        (
            "<text>one",
            "<text class='hidden version' style=display:block>one",
        ),
        ("<text>one", "<text hidden>one"),
        ("<text>one", "<text inert>one"),
        ("<text>one", "<text aria-hidden=true>one"),
        ("<text>one", "<text aria-hidden=true class=hidden>one"),
        ("<text>one", "<text style=display:none>one"),
        ("<text>one", "<text style=display:none class=open>one"),
        ("<text>one", "<text style=opacity:0>one"),
        ("<text>one", "<text style=visibility:hidden>one"),
        ("<text>one", "<text style=display:block class=hidden>one"),
        ("<g>", "<g class=hidden>"),
        ("<g>", "<g class=shut>"),
        ("<g>", "<g hidden>"),
        ("<g>", "<g inert>"),
        ("<g>", "<g aria-hidden=true>"),
        ("<g>", "<g style=display:none>"),
        ("<g>", "<g class='hidden version'>"),
        ("<div>", "<div class=hidden>"),
        ("<div>", "<div class=shut>"),
        ("<div>", "<div aria-hidden=true>"),
        ("<div>", "<div inert>"),
        ("<div>", "<div class='hidden version'>"),
        ("a<svg", "<div class=hidden>a<svg"),
    ];
    varied("<style>.shut{display:none}.open{display:inline!important}</style>a<svg><g><text>one thing</text></g><text>two</text><foreignObject><div>three</div></foreignObject></svg>b", changes, &mut cases);
    // The same for a title, which is what an icon in a table says.
    let titles: Vec<Change> = changes
        .iter()
        .filter(|(from, _)| from.starts_with("<text>"))
        .map(|(_, to)| {
            (
                "<title>",
                &*to.replace("<text", "<title").replace(">one", ">").leak(),
            )
        })
        .collect();
    // And for an icon or what is around it.
    for (tag, base) in [
        ("svg", "<svg aria-label=yes></svg>"),
        ("i", "<i role=img aria-label=yes></i>"),
        ("b", "<b><svg aria-label=yes></svg></b>"),
        ("g", "<svg><g><title>yes</title></g></svg>"),
    ] {
        let (from, to) = (&*format!("<{tag}").leak(), format!("<{tag}"));
        let icons: Vec<Change> = titles
            .iter()
            .map(|(_, title)| {
                (
                    from,
                    &*title
                        .replace("<title", &to)
                        .trim_end_matches('>')
                        .to_owned()
                        .leak(),
                )
            })
            .collect();
        varied(&format!("<style>.shut{{display:none}}.open{{display:inline!important}}</style><table><tr><td>a</td><td>{base}</td></tr></table>x"), &icons, &mut cases);
        varied(&format!("<table><tr><td>a</td><td>{base} </td></tr><tr><td>{base}{base}</td><td>b</td></tr></table>x"), &icons, &mut cases);
    }
    let style = ".shut{display:none}.open{display:inline!important}";
    for icon in [
        "<title>yes</title>",
        "<title>yes</title><title>no</title>",
        "<title>yes</title><text>two</text>",
        "<title><b>yes</b></title>",
    ] {
        for rules in [format!("<style>{style}</style>"), String::new()] {
            varied(&format!("{rules}<table><tr><td>a</td><td><svg width=9>{icon}</svg></td></tr></table>x <svg>{icon}<text>three words here</text></svg>"), &titles, &mut cases);
        }
    }
    for unit in [
        "", "px", "pt", "pc", "cm", "mm", "in", "q", "rem", "em", "ex", "ch", "vw", "%", "PX",
        "Rem", "p", "pxx", " px",
    ] {
        for number in ["1", "0", "0.0", ".5", "-1", "1e2", "x", "", "+1"] {
            cases.push(format!(
                "a<svg aria-label=L><text><tspan style='font-size:0'><tspan style='font-size:{number}{unit}'>three words here</tspan></tspan></text></svg>\
                 <svg width='{number}{unit}'><text>one two</text><text>three four</text><text>five</text></svg>"
            ));
        }
    }
    for count in 28..36 {
        let texts: String = (0..count).map(|n| format!("<text>t{n}</text>")).collect();
        cases.push(format!("a<svg>{texts}</svg>"));
        cases.push(format!("a<svg><text>t1</text>{texts}</svg>"));
    }
    cases
}

/// Boxes that say that a page is old, which count even when they are hidden.
pub fn notices() -> Vec<String> {
    let mut cases = Vec::new();
    // Links that skip the menu, in boxes with other things.
    varied(
        "<body><div><a href=#a>Skip to a</a><a href=#b>Skip to b</a></div><p>text",
        &[
            ("<div>", "<ul><li>"),
            ("<div>", "<ol><li><a href=#c>skip to c</a></li><li>"),
            ("<div>", "<nav>"),
            ("<div>", "<p>"),
            ("<div>", "<x-y>"),
            ("<div>", "<section><h2>h</h2>"),
            ("<div>", "<main>"),
            ("<div>", "<div>words"),
            ("<div>", "<div><i>words</i>"),
            ("<div>", "<div> "),
            ("<div>", "<div><a href=/x>x</a>"),
            ("<div>", "<div><div>"),
            ("<div>", "<td>"),
            ("</div>", "<a href=/x>x</a></div>"),
            ("</div>", "words</div>"),
            ("</div>", "<b>words</b></div>"),
            ("</div>", "</li></ul>"),
            ("</div>", "</li><li>words</li></ul>"),
            ("href=#a", "href=#"),
            ("href=#a", "href=/a"),
            ("href=#a", ""),
            ("Skip to a", "Skip"),
            ("Skip to a", "SKIP TO <b>a</b>"),
            ("Skip to a", "skip to {48}"),
            ("</a><a", "</a> <a"),
            ("</a><a", "</a> | <a"),
        ],
        &mut cases,
    );
    let changes: &[Change] = &[
        ("version-warning", "version"),
        ("version-warning", "x_warning"),
        ("version-warning", "Version"),
        ("version-warning", "versions"),
        ("version-warning", "warnings"),
        ("version-warning", "x"),
        ("shut", "hidden"),
        ("shut", "d-none"),
        ("shut", "is-hidden"),
        ("shut", "tab-pane"),
        ("shut", "hidden md:block"),
        ("shut", "go-Hidden"),
        ("shut", "u-hidden"),
        ("shut", "sr-only"),
        ("shut", "inactive"),
        (" id=n", " role=alert"),
        (" id=n", " role=note"),
        (" id=n", " role='x ALERT'"),
        (" id=n", " aria-hidden=false"),
        (" id=n", " aria-hidden=true"),
        (" id=n", " aria-hidden"),
        (" id=n", " aria-hidden=' FALSE '"),
        (" id=n", " hidden"),
        (" id=n", " inert"),
        (" id=n", " style=display:block"),
        (" id=n", " style=display:none"),
        (" id=n", " style=visibility:visible"),
        (" id=n", " style=opacity:0"),
        (" id=n", " style=color:red"),
        (" id=n", " style='display:block;visibility:hidden'"),
        ("<main>", "<main><article>"),
        ("<main>", "<div>"),
        ("<main>", "<main><nav>"),
        ("<a href=/new>new</a>", ""),
        ("<a href=/new>new</a>", "<h2>new</h2>"),
        ("This is old.", ""),
        (
            "<p>text",
            "<style>.version-warning{display:none}</style><p>text",
        ),
        (
            "<p>text",
            "<style>.version-warning{display:block!important}</style><p>text",
        ),
    ];
    for tag in [
        "div", "span", "aside", "section", "p", "li", "button", "footer",
    ] {
        varied(&format!("<main><{tag} class='version-warning shut' id=n>This is old. <a href=/new>new</a></{tag}><p>text</main>"), changes, &mut cases);
    }
    cases
}

pub fn scripted() -> Vec<String> {
    let mut cases = Vec::new();
    varied(
        "<main><!--$?--><template id=\"B:0\"></template><p>wait</p><!--/$--><p>end</p></main><div hidden id=\"S:0\"><p>done</p>x</div><script>$RC(\"B:0\",\"S:0\")</script>",
        &[
            ("<!--$?-->", ""), ("<!--$?-->", "<!--$-->"), ("<p>wait", "<!--$--><p>wait"), ("<p>wait", "<!--$?--><p>wait"), ("<p>wait", "<!--$~--><p>wait"), ("<p>wait", "<!--$!--><p>wait"), ("<p>wait", "<!--&--><p>wait"),
            ("<p>wait", "<!--x--><p>wait"), ("<p>wait", "<!--/$--><p>wait"), ("<p>end", "<!--/$--><p>end"), ("<p>end", "<!--/&--><p>end"), ("<!--/$-->", ""), ("<!--/$-->", "<!--/&-->"), ("<!--/$-->", "</main><!--/$-->"),
            ("<template id=\"B:0\">", "<template id=\"P:0\">"), ("<template id=\"B:0\">", "<template>"), ("<template id=\"B:0\"></template>", "<i id=\"B:0\"></i>"), ("<template id=\"B:0\">", "<template id=\"B:0\"></template><template id=\"B:0\">"),
            ("<div hidden", "<div"), ("<div hidden", "<p hidden"), ("id=\"S:0\"", "id=\"S:1\""), ("id=\"S:0\"", "id=\"T:0\""), ("<p>done</p>x", ""), ("<p>done</p>x", "<template id=\"B:1\"></template>"),
            ("</main>", "</main><div hidden id=\"S:0\">other</div>"), ("$RC(", "$RS("), ("$RC(", "$RX("), ("$RC(", "x$RC("), ("$RC(", "x.$RC("), ("$RC(", "$RC ("), ("$RC(", "$RC( "), ("$RC(", "//$RC("), ("$RC(", "//\n$RC("),
            ("$RC(", "/*$RC("), ("$RC(", "/**/$RC("), ("$RC(", "'$RC("), ("$RC(", "'\\'';$RC("), ("$RC(", "`x`;$RC("), ("$RC(", "$RC=1;$RC("), ("$RC(", "$RC(\"B:1\",\"S:1\");$RC("), ("\"B:0\",", "'B:0',"), ("\"B:0\",", "`B:0`,"),
            ("\"B:0\",", "\"B:0\" , "), ("\"B:0\",", "\"B:0\" "), ("\"B:0\",\"S:0\"", "\"S:0\",\"P:0\""), ("\"B:0\",\"S:0\"", "\"P:0\",\"S:0\""), ("\"S:0\")", "\"S:0\",\"x\")"), ("\"S:0\")", "\"S:0\""), ("\"S:0\")", "\"S\\u003a0\")"), ("\"S:0\")", "'S:0')"),
            ("<script>", "<script src=x>"), ("<script>", "<script type=module>"), ("<script>", "<script type=' text/JavaScript '>"), ("<script>", "<script type=application/json>"), ("<script>", "<script type>"), ("<script>", "<script type=text/ecmascript>"),
            ("</script>", "</script><script>$RC(\"B:0\",\"S:0\")</script>"), ("<main>", "<main><div hidden id=\"S:0\">"), ("<main>", "<main><script>$RC(\"B:0\",\"S:0\")</script>"),
        ],
        &mut cases,
    );
    let long = "b".repeat(210);
    varied(
        &format!(
            "<main><div role=contentinfo>{long}</div><p>{}</p></main><footer>f</footer>",
            "c".repeat(100)
        ),
        &[
            ("<main>", "<main hidden>"),
            ("<main>", "<main><div hidden>"),
            ("<main>", "<main><div>"),
            ("<main>", "<div role=main>"),
            ("<main>", "<div>"),
            ("<main>", "<article>"),
            ("contentinfo", "'x ContentInfo'"),
            ("contentinfo", "banner"),
            ("<div role=contentinfo>", "<footer role=contentinfo>"),
            ("<div role=contentinfo>", "<div role=contentinfo hidden>"),
            (
                "<div role=contentinfo>",
                "<div role=contentinfo><b hidden>x</b>",
            ),
            ("cc</p>", "cc</p>{120}"),
            ("bb</div>", "bb</div>{205}"),
            ("bbbbbbbbbb</div>", "</div>"),
            ("bbbbbbbbbbb</div>", "</div>"),
            ("bb</div>", "bb<nav>{300}</nav></div>"),
            ("</main>", "<div role=contentinfo>{201}</div></main>"),
            ("</main>", "<div role=contentinfo>{400}</div></main>"),
        ],
        &mut cases,
    );
    varied(
        "<main><noscript><p>pppppppppp</p><h2>hhhhhhhhhh</h2></noscript><p>short</p></main>",
        &[
            ("pppppppppp", "{180}"),
            ("pppppppppp", "{190}"),
            ("pppppppppp", "{189}"),
            ("pppppppppp", "{200}"),
            ("pppppppppp", "{199}"),
            ("pppppppppp", "{198} x"),
            ("pppppppppp", "<b title='{200}'>x</b>"),
            ("pppppppppp", "<i hidden>{200}</i>"),
            ("pppppppppp", "<nav>{200}</nav>"),
            ("pppppppppp", "<!--{200}-->"),
            ("short", "{190}"),
            ("short", "{200}"),
            ("short", "{199}"),
            ("short", "{195}"),
            ("<main>", "<main hidden>"),
            ("<main>", "<div>"),
            ("<main>", "<div role=main>"),
            ("<main>", "<main><div>"),
            ("<main>", "<main><div hidden>"),
            ("<noscript>", "<noscript><noscript>"),
            (
                "</noscript>",
                "</noscript><noscript><p>{220}</p></noscript>",
            ),
            ("</main>", "</main><main><noscript>{220}</noscript></main>"),
            ("<p>short", "<style>x</style><p>short"),
            ("<main>", "<main>{300}"),
        ],
        &mut cases,
    );
    for count in 0..12 {
        let long = "b".repeat(220);
        cases.push(format!(
            "{}<main></main>",
            format!("<main><noscript><p>{long}</p></noscript></main>").repeat(count)
        ));
        cases.push(format!(
            "<main>{}</main>",
            format!("<div role=contentinfo>{long}</div>").repeat(count)
        ));
        cases.push(format!(
            "<main><div role=contentinfo>x</div>{}</main>",
            format!("<div role=contentinfo>{long}</div>").repeat(count)
        ));
    }
    varied(
        "<div><template shadowrootmode=open><p>in</p><slot>none</slot><slot name=n>other</slot></template><b>light</b><i slot=n>named</i></div>",
        &[
            ("open", "closed"), ("open", "x"), ("open", "' OPEN '"), ("<div>", "<x-y>"), ("<div>", "<table>"), ("<div>", "<div>text"), ("<slot>none</slot>", ""), ("<slot>none</slot>", "<slot></slot>"), ("<slot>none</slot>", "<slot>none</slot><slot>again</slot>"),
            ("<slot name=n>other</slot>", ""), ("<slot name=n>", "<slot name=m>"), ("<slot name=n>", "<slot name=''>"), ("slot=n", "slot=m"), ("slot=n", ""), ("slot=n", "slot"), ("<b>light</b>", ""), ("</template>", "</template><template shadowrootmode=open>second</template>"),
            ("<p>in</p>", "<p><template shadowrootmode=open>deep<slot></slot></template>in</p>"), ("<p>in</p>", "<style>p{display:none}</style><p>in</p>"), ("<p>in</p>", "<slot><b>x</b></slot>"), ("<b>light</b>", "<b slot=n>light</b>"), ("<b>light</b>", "<b hidden>light</b>"),
        ],
        &mut cases,
    );
    cases
}

/// Each character where a kind of them starts or ends, in the places that ask for the kind.
pub fn characters() -> Vec<String> {
    let kinds: [fn(char) -> bool; 6] = [
        char::is_alphabetic,
        char::is_numeric,
        char::is_whitespace,
        char::is_control,
        char::is_lowercase,
        char::is_uppercase,
    ];
    let mut found = std::collections::BTreeSet::new();
    let mut before = 'a';
    for c in (0..=0x10FFFF).filter_map(char::from_u32) {
        if kinds.iter().any(|kind| kind(c) != kind(before)) {
            found.extend([before, c]);
        }
        before = c;
    }
    found.extend("\u{200b}\u{200c}\u{200d}\u{200e}\u{200f}\u{202a}\u{202e}\u{2060}\u{2066}\u{2069}\u{feff}\u{ad}\u{fffd}\u{e000}|·•/-–−".chars());
    let mut cases = Vec::new();
    for c in found
        .into_iter()
        .filter(|c| !['<', '&', '"', '\''].contains(c))
    {
        cases.push(format!(
            "<p>a{c}b {c} c{c}</p><p>{c}</p><p>{c}{c}x</p><math><mi>{c}</mi></math><math><mn>1{c}</mn></math><math><mi>a{c}</mi></math><math><mo>{c}</mo></math>\
             <pre>{c}a{c}\n{c}</pre><svg aria-label=L><text>{c}</text></svg><table><tr><th>{c}</th><td>x{c}</td></tr></table>"
        ));
        cases.push(format!(
            "<table><tr><td><svg aria-label=yes></svg>{c}</td><td>1</td></tr></table><p><span class=sr-only>5{c}</span><span aria-hidden=true>5{c}</span>\
             <h2>a<a href=#b>{c}</a></h2><p><span><i aria-hidden=true>x</i>{c}</span><p><a href=#b>skip to {c}</a>\
             <div data-grid><div data-grid-cell>R{c}</div><div data-grid-cell data-column='a{c}'>1</div><div data-grid-cell data-column=b>2</div>\
             <div data-grid-cell>S</div><div data-grid-cell data-column='a{c}'>3</div><div data-grid-cell data-column=b>4</div></div>\
             <p>so{c}<a href=#c>a</a><p>{c}<a href=#c>a</a><p>{c}<a href=#c>a</a><p>{c}<a href=#c>a</a><p>{c}<a href=#c>a</a><p>{c}<a href=#c>a</a>"
        ));
        cases.push(format!(
            "<p class='x{c}hidden'>1</p><p class='sr-only{c}'>2</p><p style='display:none{c}'>3</p><p style='display{c}:none'>4</p><p role='{c}navigation'>5</p>\
             <p aria-hidden='true{c}'>6</p><p style='font-size:0{c}'>7</p><nav{c}>8</nav><p id='{c}' class='{c}ad-slot'>9</p>\
             <style>.q{c}{{display:none}}.r{c}.s{{display:none}}</style><p class='q{c}'>10</p><p class='r s'>11</p><p class=q>12</p>"
        ));
    }
    cases
}

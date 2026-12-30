//! Pages that nobody would write.

pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
    pub fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// Every name that has a rule of its own, and a few that have none.
pub const TAGS: &[&str] = &[
    "a",
    "address",
    "annotation-xml",
    "applet",
    "area",
    "article",
    "aside",
    "b",
    "base",
    "basefont",
    "bgsound",
    "big",
    "blockquote",
    "body",
    "br",
    "button",
    "caption",
    "center",
    "code",
    "col",
    "colgroup",
    "custom-tag",
    "dd",
    "desc",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "font",
    "footer",
    "foreignObject",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "image",
    "img",
    "input",
    "isindex",
    "keygen",
    "li",
    "lineargradient",
    "link",
    "listing",
    "main",
    "malignmark",
    "marquee",
    "math",
    "menu",
    "meta",
    "mglyph",
    "mi",
    "mn",
    "mo",
    "ms",
    "mtext",
    "nav",
    "nobr",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "plaintext",
    "pre",
    "rb",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "sarcasm",
    "script",
    "search",
    "section",
    "select",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
    "x",
    "xmp",
];

/// Names whose rules depend on each other the most.
const TANGLED: &[&str] = &[
    "a",
    "b",
    "i",
    "nobr",
    "font",
    "p",
    "div",
    "table",
    "tbody",
    "tr",
    "td",
    "caption",
    "select",
    "option",
    "template",
    "svg",
    "math",
    "mi",
    "foreignObject",
    "title",
    "li",
    "ul",
    "button",
    "form",
    "h1",
    "ruby",
    "rt",
    "object",
    "body",
    "html",
    "annotation-xml",
    "col",
    "colgroup",
];

/// What makes `<b><i></b></i>` hard, with things to stand in it.
const OVERLAPPING: &[&str] = &[
    "a", "b", "b", "i", "nobr", "font", "p", "div", "div", "li", "h1", "table", "td", "button",
    "object",
];

const ATTRS: &[&str] = &[
    " a=1",
    " a=2",
    " class=hidden",
    " class='x sr-only'",
    " hidden",
    " id=\"q\"",
    " type=hidden",
    " type=text",
    " color=red",
    " size=3",
    " style='display:none'",
    " role=main",
    " aria-hidden=TRUE",
    " xlink:href=#a href=#b",
    " xml:lang=en lang=de",
    " viewbox='0 0 1 1'",
    " definitionurl=x",
    " encoding=text/html",
    " charset=utf-8",
    " http-equiv=content-type content='charset=x'",
    " http-equiv=Content-Type content='a charset b charset = \"q\"'",
    " a b=c a=d B=e",
    " x=&amp;&lt",
    " x='&copy=1&copy;&notit;'",
    " x=\"&#x41;&#65\"",
    " /",
    "/",
    " =",
    " \"",
    " a='\r\n'",
    " a=\0",
    " shadowrootmode=open",
    " inert",
    " http-equiv=content-type content='text/html; charset'",
    " http-equiv=content-type content='charset  '",
];

const BITS: &[&str] = &[
    " ",
    "\n",
    "\r",
    "\r\n",
    "\t",
    "x",
    "one two",
    "\0",
    "\u{feff}",
    "é",
    "\u{1F600}",
    "&",
    "&amp;",
    "&amp",
    "&ampx",
    "&not",
    "&notin;",
    "&notit;",
    "&nbsp",
    "&#10",
    "&#10;",
    "&#13;",
    "&#0;",
    "&#x",
    "&#xZ",
    "&#x80;",
    "&#xD800;",
    "&#x110000;",
    "&#99999999999;",
    "&#x0000000000041;",
    "&NotEqualTilde;",
    "&CounterClockwiseContourIntegral;",
    "&;",
    "&#",
    "&#;",
    "<",
    "</",
    "</>",
    "<>",
    "<!",
    "<?php ?>",
    "<!---->",
    "<!-->",
    "<!--->",
    "<!--a-->",
    "<!--a--!>",
    "<!--<!--a-->-->",
    "<!-- - -- --- ->",
    "<!--",
    "-->",
    "<![CDATA[x]]>",
    "<![CDATA[a]b]]c\0]]]>",
    "]]>",
    "<!doctype html>",
    "<!DOCTYPE>",
    "<!doctype html public \"-//W3C//DTD HTML 4.01//EN\">",
    "<!doctype html SYSTEM 'about:legacy-compat'>",
    "<!DOCTYPE HTML PUBLIC '-//W3C//DTD HTML 4.01 Transitional//EN'>",
    "<!doctype html PUBLIC \"-//IETF//DTD HTML//\"\"x\">",
    "<!doctype x y>",
    "<!doctype\r\nhtml\r\npublic",
    "<script><!--",
    "<script><!--<script>",
    "</script>",
    "</script\u{feff}>",
    "<!--<script>",
    "</textarea>",
    "</title>",
    "</style >",
    "</scrip",
    "</xmp/>",
    "<pre>\n",
    "<pre>\r\n\n",
    "<textarea>\n",
    "<pre></>\n",
    "<pre>&#10",
    "<pre>&#10;",
    "<table> x ",
    "<table>  ",
    "<table>\0a",
    "<p></p>",
    "</p>",
    "</br>",
];

fn tag(random: &mut Random, names: &[&str], ends: usize, out: &mut Vec<u8>) {
    let end = random.below(10) < ends;
    out.extend(if end { &b"</"[..] } else { b"<" });
    let name = random.pick(names);
    if random.below(20) == 0 {
        out.extend(name.to_uppercase().bytes());
    } else {
        out.extend(name.bytes());
    }
    while random.below(5) == 0 {
        out.extend(random.pick(ATTRS).bytes());
    }
    if random.below(20) == 0 {
        out.push(b'/');
    }
    if random.below(60) != 0 {
        out.push(b'>');
    }
}

fn soup(random: &mut Random, count: usize, out: &mut Vec<u8>) {
    let (names, ends) = random.pick(&[(TAGS, 4), (TANGLED, 4), (OVERLAPPING, 2)]);
    for _ in 0..count {
        if random.below(4) == 0 {
            out.extend(random.pick(BITS).bytes());
        } else {
            tag(random, names, ends, out);
        }
    }
}

/// So many open elements that what follows is around the limit of pleb's depth.
fn tower(random: &mut Random, out: &mut Vec<u8>) {
    const FLOORS: &[&str] = &[
        "<div>",
        "<div class=w>",
        "<span>",
        "<ul><li>",
        "<b><p>",
        "<x>",
        "<svg><g>",
    ];
    let floor = random.pick(FLOORS);
    let height = (495 + random.below(20)) / floor.matches('<').count();
    for _ in 0..height {
        out.extend(floor.bytes());
    }
}

fn piece<'a>(random: &mut Random, text: &'a [u8]) -> &'a [u8] {
    let start = random.below(text.len() + 1);
    let most = 1 << random.below(10);
    let size = random.below(most);
    &text[start..(start + size).min(text.len())]
}

fn change(random: &mut Random, text: &mut Vec<u8>, from: &[String]) {
    let at = random.below(text.len() + 1);
    let mut new = Vec::new();
    let mut end = at;
    match random.below(8) {
        0 => {
            let most = 1 << random.below(8);
            end = (at + random.below(most)).min(text.len());
        }
        1 => new.extend(piece(random, text)),
        2 => {
            let other = random.below(from.len());
            new.extend(piece(random, from[other].as_bytes()));
        }
        3 => new.extend(random.pick(BITS).bytes()),
        4 if at < text.len() => {
            end = at + 1;
            new.push(random.next() as u8);
        }
        5 if random.below(12) == 0 => tower(random, &mut new),
        _ => {
            let count = 1 + random.below(3);
            soup(random, count, &mut new);
        }
    }
    text.splice(at..end, new);
}

/// The same seed always gives the same ones.
pub fn mutated(seed: u64, count: usize, from: &[String]) -> Vec<String> {
    let mut random = Random(seed);
    (0..count)
        .map(|n| {
            let mut text = Vec::new();
            if n % 2 == 0 {
                if random.below(16) == 0 {
                    tower(&mut random, &mut text);
                }
                let size = 1 + random.below(80);
                soup(&mut random, size, &mut text);
            } else {
                // Large pages would take most of the time and hold little that is new.
                let other = random.below(from.len());
                let old = from[other].as_bytes();
                let start = if old.len() > 6000 {
                    random.below(old.len() - 6000)
                } else {
                    0
                };
                text.extend(&old[start..(start + 6000).min(old.len())]);
                for _ in 0..1 + random.below(6) {
                    change(&mut random, &mut text, from);
                }
            }
            String::from_utf8_lossy(&text).into_owned()
        })
        .collect()
}

/// Character numbers around every limit that they have.
pub fn numbers() -> Vec<String> {
    let limits = [
        0, 0x20, 0x80, 0xA0, 0xD800, 0xDC00, 0xE000, 0xFDD0, 0xFDF0, 0x10000, 0x110000,
    ];
    let near = limits
        .iter()
        .flat_map(|limit: &u64| limit.saturating_sub(34)..limit + 34);
    let large = [
        0x1FFFFF,
        0x10FFFF0,
        0x10FFFFF,
        0xFFFFFFFF,
        0x100000041,
        u64::MAX / 16,
    ];
    let mut cases = Vec::new();
    for number in near.chain(large) {
        for number in [
            format!("&#{number}"),
            format!("&#x{number:x}"),
            format!("&#X000{number:X}"),
        ] {
            for end in [";", "", "g", "0"] {
                cases.push(format!("<pre>{number}{end}\n<p title='{number}{end}'>"));
            }
        }
    }
    cases
}

/// Every tag, not closed.
pub fn open() -> Vec<String> {
    let pages = TAGS.iter().flat_map(|tag| {
        ["@,", "@<div>,", "<b>@,", "<ul><li>@,", "<table><tr><td>@,"]
            .map(|page| page.replace('@', &format!("<{tag}>")))
    });
    pages.collect()
}

/// Every tag and attribute right where pleb no longer lets the page get deeper. For some that is later than for
/// others.
pub fn towers() -> Vec<String> {
    let tags = TAGS.iter().map(|name| (name.to_string(), *name));
    let attrs = ATTRS.iter().map(|attr| (format!("div{attr}"), "div"));
    let mut cases = Vec::new();
    for (tag, name) in tags.chain(attrs) {
        for floor in ["<div>", "<x y=z>", "<div hidden>"] {
            for height in (474..480).chain(503..508) {
                let tower = floor.repeat(height);
                cases.push(format!(
                    "<body>{tower}<{tag}><i>1<p class=a>2<{tag}>3</{name}>4<table>5<td id=b>6<b>7<p>8</b>9"
                ));
            }
        }
    }
    cases
}

/// Attributes that change their names or their meaning in images and formulas.
pub fn foreign() -> Vec<String> {
    const PREFIXED: &[&str] = &[
        "xlink:actuate",
        "xlink:arcrole",
        "xlink:href",
        "xlink:role",
        "xlink:show",
        "xlink:title",
        "xlink:type",
        "xlink:label",
        "xml:lang",
        "xml:space",
        "xml:base",
        "xmlns",
        "xmlns:xlink",
        "xmlns:svg",
        "xlink",
        "xml:",
        "definitionurl",
        "definitionURL",
        "viewbox",
        "color",
        "face",
        "size",
        "COLOR",
        "href",
        "lang",
        "title",
    ];
    let mut cases = Vec::new();
    for place in [
        "",
        "<svg>",
        "<math>",
        "<svg><g>",
        "<svg><desc>",
        "<math><mi>",
        "<math><annotation-xml>",
    ] {
        for name in ["svg", "math", "font", "g", "mi", "a", "p", "annotation-xml"] {
            for a in PREFIXED {
                for b in PREFIXED {
                    cases.push(format!(
                        "{place}<{name} {a}=1 {b}=2>x<g {b}=3 {a}=4 /></{name}>y"
                    ));
                }
            }
        }
    }
    cases
}

/// Formatting elements that are closed around more and more blocks.
pub fn tangles() -> Vec<String> {
    let mut cases = Vec::new();
    for outer in ["b", "a", "nobr"] {
        for inner in ["i", "b", "b class=x", "a", "span", "nobr"] {
            for block in ["div", "p", "li", "table><td", "object", "svg><desc"] {
                for count in 0..12 {
                    for at in 0..=count {
                        let below = format!("<{block}>").repeat(at);
                        let above = format!("<{block}>").repeat(count - at);
                        cases.push(format!(
                            "<{outer}>1{below}<{inner}>2{above}3</{outer}>4<p>5</i>6<{outer}>7</{outer}>8"
                        ));
                    }
                }
            }
        }
    }
    cases
}

/// Every way to name an encoding or to fail at it. Where one is found, html5ever drops a byte order
/// mark after the tag.
pub fn encodings() -> Vec<String> {
    let mut contents = Vec::new();
    for start in ["", "text/html; ", "chars", "charset ", "\u{e9}"] {
        for word in ["charset", "CharSet", "charse", ""] {
            for equals in ["", " ", "=", " = ", "\n=\t", "=="] {
                for value in [
                    "",
                    "x",
                    "'x'",
                    "''",
                    "'x",
                    "x'",
                    "'",
                    "x y",
                    "&quot;x&quot;",
                    "&quot;x'",
                    ";",
                ] {
                    contents.push(format!("{start}{word}{equals}{value}"));
                }
            }
        }
    }
    let tags = contents.iter().flat_map(|content| {
        [
            format!("<meta http-equiv=content-type content=\"{content}\">"),
            format!("<meta content=\"{content}\" http-equiv=CONTENT-TYPE charset2=x>"),
            format!("<meta http-equiv=refresh content=\"{content}\">"),
            format!("<meta content=\"{content}\">"),
        ]
    });
    let others = [
        "meta http-equiv=content-type",
        "meta",
        "link",
        "base",
        "bgsound",
        "script",
        "div",
        "img",
    ];
    let others = others
        .iter()
        .map(|name| format!("<{name} charset=x></{name}>"));
    let ends = ["\u{feff}\u{feff}x", "x\u{feff}"];
    let pages = tags
        .chain(others)
        .flat_map(|tag| ends.map(|end| format!("{tag}{end}")));
    pages.collect()
}

/// Every tag with every other, in the places that have rules of their own.
pub fn pairs() -> Vec<String> {
    const PLACES: &[&str] = &[
        "<!doctype html>",
        "<head>",
        "<!doctype html><p><b>",
        "<table>",
        "<table><tbody><tr><td>",
        "<table><tr>",
        "<table><caption>",
        "<table><colgroup>",
        "<select>",
        "<svg>",
        "<svg><desc>",
        "<math><mi>",
        "<template>",
        "<frameset>",
        "<button><a>",
        "<ul><li>",
    ];
    let mut cases = Vec::new();
    for place in PLACES {
        for a in TAGS {
            for b in TAGS {
                cases.push(format!("{place}<{a}>1<{b}>2</{a}>3</{b}>4<p>5"));
                cases.push(format!("{place}<{a}><{b}><{a}>1<p>2</{b}> <li>3"));
            }
        }
    }
    cases
}

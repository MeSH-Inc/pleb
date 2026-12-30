//! Pages made of what pleb's own source looks for: the names in its rules and the markup in its tests.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::made::{Random, TAGS};

/// The strings in a Rust file, without those in comments.
pub fn strings(file: &[u8]) -> Vec<String> {
    let text: Vec<char> = String::from_utf8_lossy(file).chars().collect();
    let at = |n: usize| text.get(n).copied().unwrap_or('\0');
    let mut found = Vec::new();
    let mut n = 0;
    while n < text.len() {
        let hashes = text[n + 1..].iter().take_while(|c| **c == '#').count();
        match text[n] {
            '/' if at(n + 1) == '/' => {
                while n < text.len() && text[n] != '\n' {
                    n += 1;
                }
            }
            'r' if at(n + 1 + hashes) == '"' && !at(n.wrapping_sub(1)).is_alphanumeric() => {
                n += hashes + 2;
                let start = n;
                let ends = |n: usize| text[n] == '"' && (1..=hashes).all(|k| at(n + k) == '#');
                while n < text.len() && !ends(n) {
                    n += 1;
                }
                found.push(text[start..n.min(text.len())].iter().collect());
                n += hashes + 1;
            }
            '\'' if at(n + 1) == '\\' => {
                n += 3;
                while n < text.len() && text[n] != '\'' {
                    n += 1;
                }
                n += 1;
            }
            '\'' if at(n + 2) == '\'' => n += 3,
            '"' => {
                n += 1;
                let mut string = String::new();
                while n < text.len() && text[n] != '"' {
                    if text[n] != '\\' {
                        string.push(text[n]);
                        n += 1;
                        continue;
                    }
                    let number = |from: usize, end: usize| {
                        let digits: String = text[from..end.min(text.len())].iter().collect();
                        u32::from_str_radix(&digits, 16)
                            .ok()
                            .and_then(char::from_u32)
                    };
                    match at(n + 1) {
                        'n' => string.push('\n'),
                        't' => string.push('\t'),
                        'r' => string.push('\r'),
                        '0' => string.push('\0'),
                        'x' => {
                            string.extend(number(n + 2, n + 4));
                            n += 2;
                        }
                        'u' => {
                            let start = n + 3;
                            while n < text.len() && text[n] != '}' {
                                n += 1;
                            }
                            string.extend(number(start, n));
                            n -= 1;
                        }
                        '\n' => {
                            while at(n + 2).is_whitespace() {
                                n += 1;
                            }
                        }
                        other => string.push(other),
                    }
                    n += 2;
                }
                found.push(string);
                n += 1;
            }
            _ => n += 1,
        }
    }
    found
}

/// Those strings that hold markup.
pub fn documents(strings: impl Iterator<Item = String>) -> Vec<String> {
    let markup = |text: &String| {
        let mut pairs = text.as_bytes().windows(2);
        text.len() > 7 && pairs.any(|pair| pair[0] == b'<' && pair[1].is_ascii_alphabetic())
    };
    let texts: BTreeSet<String> = strings.filter(markup).collect();
    texts.into_iter().collect()
}

const ATTRS: &[&str] = &[
    "alt",
    "aria-busy",
    "aria-colindex",
    "aria-colspan",
    "aria-controls",
    "aria-expanded",
    "aria-haspopup",
    "aria-hidden",
    "aria-label",
    "aria-labelledby",
    "aria-selected",
    "bevelled",
    "checked",
    "colspan",
    "content",
    "data-cfemail",
    "data-column",
    "data-depth",
    "data-grid",
    "data-grid-cell",
    "data-icon",
    "data-line-number",
    "data-nosnippet",
    "data-plan",
    "data-state",
    "disabled",
    "display",
    "encoding",
    "for",
    "formaction",
    "height",
    "hidden",
    "href",
    "indent",
    "inert",
    "lang",
    "linethickness",
    "name",
    "open",
    "rel",
    "role",
    "rowspan",
    "scope",
    "shadowrootmode",
    "src",
    "srcset",
    "summary",
    "tabindex",
    "target",
    "title",
    "type",
    "value",
    "width",
];
const PROPERTIES: &[&str] = &[
    "display",
    "visibility",
    "opacity",
    "font-size",
    "text-indent",
    "clip",
    "clip-path",
    "transform",
    "overflow",
    "overflow-x",
    "overflow-y",
    "width",
    "max-width",
    "height",
    "max-height",
    "position",
    "left",
    "top",
    "background-clip",
    "-webkit-background-clip",
    "color",
    "background-color",
    "background",
    "margin",
    "DISPLAY",
];
const VALUES: &[&str] = &[
    "none",
    "NONE",
    "block",
    "hidden",
    "collapse",
    "visible",
    "0",
    "0px",
    "0.0em",
    "0%",
    "1",
    ".5",
    "+0",
    "-0",
    "1px",
    "100%",
    "-9999px",
    "-1000px",
    "-999px",
    "-1e4px",
    "absolute",
    "fixed",
    "relative",
    "auto",
    "text",
    "rect(0,0,0,0)",
    "rect(0 0 0 0)",
    "rect(1px, 1px, 1px, 1px)",
    "inset(50%)",
    "inset(100% 0)",
    "circle(0)",
    "scale(0)",
    "scale(1, 0)",
    "scaleX(0)",
    "scaleY(1)",
    "matrix(0,0,0,0,1,1)",
    "matrix(1,0,0,1,0,0)",
    "scale3d(0,1,1)",
    "translate(1px) scale(0)",
    "white",
    "#fff",
    "#ffffff",
    "#fff0",
    "#ffffff00",
    "#000",
    "#fefefe",
    "black",
    "transparent",
    "rgb(255,255,255)",
    "rgba(0,0,0,0)",
    "rgb(0 0 0 / 0%)",
    "rgb(100% 100% 100%)",
    "red",
    "rgba(255,255,255,.995)",
    "inherit",
    "",
    "inf",
    "nan",
];
const TEXTS: &[&str] = &[
    " ",
    "\n",
    "\u{a0}",
    "\u{200b}",
    "\u{feff}",
    "|",
    " | ",
    "·",
    "[-]",
    "[+]",
    "•",
    ",",
    ".",
    "-",
    "1",
    "2",
    "3",
    "4",
    "1\n2\n3\n4",
    "(1)",
    "[2.1]",
    "$5",
    "5",
    "12 comments",
    "+",
    "=",
    "x",
    "y",
    "×",
    "≤",
    "é",
    "日本語",
    "²",
    "\u{202e}",
    "\u{1}",
    "\r\n",
    "$x^2$",
    "\\frac{1}{2}",
    "Copy",
    "Skip to content",
    "Copy page",
    "email protected",
    "[email\u{a0}protected]",
    "Plan",
    "Pro",
    "Free",
    "Yes",
    "No",
];
const PROSE: &str =
    "The quick brown fox jumps over the lazy dog, and then, since nobody minds, it \
    does so again. Rivers bend where the ground is soft; towns follow, slowly, for the water. What \
    was built there lasted longer than its makers had planned, which is rare enough to be noted. ";

struct Page<'a> {
    random: &'a mut Random,
    words: &'a [String],
    phrases: &'a [String],
    snippets: &'a [String],
    /// Few of each, so that one part of a page names another.
    classes: Vec<String>,
    ids: Vec<String>,
    out: String,
}

impl Page<'_> {
    fn chance(&mut self, one_in: usize) -> bool {
        self.random.below(one_in) == 0
    }

    fn word(&mut self) -> String {
        self.words[self.random.below(self.words.len())].clone()
    }

    fn class(&mut self) -> String {
        if self.chance(2) {
            return self.word();
        }
        self.classes[self.random.below(self.classes.len())].clone()
    }

    fn id(&mut self) -> String {
        if self.chance(6) {
            return self.word();
        }
        self.ids[self.random.below(self.ids.len())].clone()
    }

    fn style(&mut self) -> String {
        let mut style = String::new();
        for _ in 0..1 + self.random.below(3) {
            let end = self
                .random
                .pick(&["", "", "", "!important", " ! IMPORTANT"]);
            let (name, value) = (self.random.pick(PROPERTIES), self.random.pick(VALUES));
            write!(style, "{name}: {value}{end};").unwrap();
        }
        style
    }

    fn value(&mut self, name: &str) -> String {
        match name {
            "class" => {
                let count = 1 + self.random.below(3);
                (0..count)
                    .map(|_| self.class())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            "style" => self.style(),
            "id" | "for" | "aria-controls" | "aria-labelledby" | "name" => self.id(),
            "href" => match self.random.below(8) {
                0 | 1 => format!("#{}", self.id()),
                2 => "/cdn-cgi/l/email-protection#2a434c456a4f524b475a464f04494547".into(),
                3 => format!("/{}?id=1&{}=2", self.word(), self.word()),
                4 => self
                    .random
                    .pick(&["#", "", "javascript:void(0)", "?", "mailto:a@b.c"])
                    .into(),
                _ => format!("https://example.com/{}", self.word()),
            },
            "data-cfemail" => "2a434c456a4f524b475a464f04494547".into(),
            "encoding" => self
                .random
                .pick(&["application/x-tex", "application/x-latex", ""])
                .into(),
            "shadowrootmode" => self.random.pick(&["open", " Closed ", "x"]).into(),
            "colspan" | "rowspan" | "indent" | "data-depth" | "aria-colindex" | "tabindex" => self
                .random
                .pick(&["1", "2", "3", " 4 ", "+1", "0", "40", "x", "17"])
                .into(),
            "width" | "height" => self
                .random
                .pick(&["16", "63.5px", "64", "200", "100%", "x"])
                .into(),
            _ => match self.random.below(6) {
                0 => "true".into(),
                1 => self
                    .random
                    .pick(&["", "false", "open", "block", "row", "1", " TRUE "])
                    .into(),
                2 => self.phrase(),
                _ => self.word(),
            },
        }
    }

    fn phrase(&mut self) -> String {
        self.phrases[self.random.below(self.phrases.len())].clone()
    }

    fn attrs(&mut self) {
        while !self.chance(3) {
            let name = match self.random.below(8) {
                0..=2 => "class".to_owned(),
                3 => "id".to_owned(),
                4 => self
                    .random
                    .pick(&["style", "role", "hidden", "aria-hidden", "href"])
                    .to_owned(),
                5 | 6 => self.random.pick(ATTRS).to_owned(),
                _ => self.word(),
            };
            let value = self.value(&name).replace('"', "&quot;");
            write!(self.out, " {name}=\"{value}\"").unwrap();
        }
    }

    fn text(&mut self) {
        match self.random.below(8) {
            0..=2 => {
                let text = self.random.pick(TEXTS);
                self.out.push_str(text);
            }
            3 => {
                let text = self.word();
                self.out.push_str(&text);
            }
            4 => {
                let text = self.phrase();
                self.out.push_str(&text);
            }
            _ => {
                let size = self.random.pick(&[4, 10, 24, 33, 60, 100, 160, 300, 700]);
                let start = self.random.below(PROSE.len());
                self.out
                    .extend(PROSE.chars().cycle().skip(start).take(size));
            }
        }
    }

    fn open(&mut self, tag: &str) {
        write!(self.out, "<{tag}").unwrap();
        self.attrs();
        self.out.push('>');
    }

    /// `child` in `tag`, up to `most` times.
    fn many(&mut self, tag: &str, most: usize, mut child: impl FnMut(&mut Self)) {
        self.open(tag);
        for _ in 0..1 + self.random.below(most) {
            child(self);
        }
        write!(self.out, "</{tag}>").unwrap();
    }

    fn inside(&mut self, depth: usize) {
        for _ in 0..self.random.below(4) {
            self.node(depth);
        }
    }

    fn math(&mut self, depth: usize) {
        let tags = [
            "mi",
            "mn",
            "mo",
            "mrow",
            "mfrac",
            "msqrt",
            "mroot",
            "msup",
            "msub",
            "msubsup",
            "mtable",
            "semantics",
            "annotation",
            "mtr",
            "mtd",
        ];
        let tag = self.random.pick(&tags);
        write!(self.out, "<{tag}").unwrap();
        if self.chance(6) || tag == "annotation" {
            self.out.push_str(" encoding=application/x-tex");
        }
        self.out.push('>');
        let count = match tag {
            "mi" | "mn" | "mo" | "annotation" => {
                let text = self.random.pick(&[
                    "x", "sin", "1", "2.5", "+", "=", "−", "×", "(", ")", "∑", "é", "²", "", "∘",
                ]);
                self.out.push_str(text);
                0
            }
            "mfrac" | "mroot" | "msup" | "msub" => 2,
            "msubsup" => 3,
            _ => 1 + self.random.below(3),
        };
        for _ in 0..count {
            match tag {
                "mtable" if !self.chance(8) => self.many_plain("mtr", |page| {
                    page.many_plain("mtd", |page| page.math(depth.saturating_sub(1)))
                }),
                _ if depth == 0 => self.out.push_str("<mi>a</mi>"),
                _ => self.math(depth - 1),
            }
        }
        write!(self.out, "</{tag}>").unwrap();
    }

    fn many_plain(&mut self, tag: &str, mut child: impl FnMut(&mut Self)) {
        write!(self.out, "<{tag}>").unwrap();
        for _ in 0..1 + self.random.below(2) {
            child(self);
        }
        write!(self.out, "</{tag}>").unwrap();
    }

    fn sheet(&mut self) {
        self.out.push_str("<style>");
        for _ in 0..1 + self.random.below(5) {
            let media = self.chance(4);
            if media {
                let query = self.random.pick(&[
                    "screen",
                    "print",
                    "(max-width: 600px)",
                    "(min-width: 600px)",
                    "not print",
                    "screen and (min-width:40em)",
                    "(prefers-color-scheme: dark)",
                    "all, print",
                ]);
                write!(self.out, "@media {query} {{").unwrap();
            }
            for n in 0..1 + self.random.below(2) {
                if n > 0 {
                    self.out.push(',');
                }
                let tag = self
                    .random
                    .pick(&["", "", "", "div", "span", "p", "*", ".a > ", "a:hover "]);
                let name = if self.chance(4) {
                    format!("#{}", self.id())
                } else {
                    format!(".{}", self.class())
                };
                let more = self
                    .random
                    .pick(&["", "", "", ".b", ":hover", "::before", "[x]", ":not(.a)"]);
                write!(self.out, "{tag}{name}{more}").unwrap();
            }
            let style = self.style();
            write!(self.out, "{{{style}}}").unwrap();
            if media {
                self.out.push('}');
            }
            if self.chance(8) {
                self.out.push_str("/* } */");
            }
        }
        self.out.push_str("</style>");
    }

    fn node(&mut self, depth: usize) {
        if depth == 0 {
            return self.text();
        }
        let below = depth - 1;
        match self.random.below(24) {
            0..=5 => self.text(),
            6 => {
                self.many("table", 4, |page| {
                    page.many("tr", 4, |page| {
                        let cell = page.random.pick(&["td", "td", "td", "th"]);
                        page.open(cell);
                        page.inside(below);
                        write!(page.out, "</{cell}>").unwrap();
                    })
                });
            }
            7 => {
                let list = self.random.pick(&["ul", "ol", "nav", "div", "menu"]);
                self.many(list, 7, |page| {
                    page.many("li", 1, |page| {
                        page.many("a", 1, Self::text);
                        if page.chance(3) {
                            page.text();
                        }
                    })
                });
            }
            8 => self.many("svg", 4, |page| {
                let tag =
                    page.random
                        .pick(&["text", "title", "g", "desc", "foreignObject", "defs"]);
                page.open(tag);
                page.text();
                write!(page.out, "</{tag}>").unwrap();
            }),
            9 => {
                self.open("math");
                for _ in 0..1 + self.random.below(3) {
                    self.math(3);
                }
                self.out.push_str("</math>");
            }
            10 => {
                self.open("pre");
                self.inside(below);
                self.many("code", 3, |page| page.inside(below));
                self.out.push_str("</pre>");
            }
            11 => {
                let label = self.random.pick(&["button", "a", "summary", "label"]);
                for _ in 0..1 + self.random.below(6) {
                    self.many(label, 1, Self::text);
                }
            }
            12 => {
                let snippet = self.snippets[self.random.below(self.snippets.len())].clone();
                self.out.push_str(&snippet);
            }
            13 => self.sheet(),
            14 => {
                let comment = self.random.pick(&["$", "/$", "$?", "x"]);
                write!(self.out, "<!--{comment}-->").unwrap();
            }
            n => {
                let tag = if n < 18 {
                    self.random
                        .pick(&["div", "div", "section", "span", "p", "main", "article"])
                } else {
                    self.random.pick(TAGS)
                };
                self.open(tag);
                self.inside(below);
                write!(self.out, "</{tag}>").unwrap();
            }
        }
    }
}

/// The same seed always gives the same ones.
pub fn invented(seed: u64, count: usize, strings: Vec<String>) -> Vec<String> {
    let all: BTreeSet<String> = strings.into_iter().collect();
    let plain = |text: &&String| !text.contains(['<', '\n', '\0']) && !text.is_empty();
    let word = |text: &&String| text.len() <= 40 && !text.contains([' ', '"', '\'', '>', '=', '/']);
    let words: Vec<String> = all.iter().filter(plain).filter(word).cloned().collect();
    let phrases: Vec<String> = all
        .iter()
        .filter(plain)
        .filter(|text| text.contains(' ') && text.len() < 90)
        .cloned()
        .collect();
    let snippets: Vec<String> = all
        .iter()
        .filter(|text| text.contains('<') && text.contains('>') && (8..1500).contains(&text.len()))
        .cloned()
        .collect();
    let mut random = Random(seed);
    (0..count)
        .map(|_| {
            let mut names = |count: usize| -> Vec<String> {
                (0..count)
                    .map(|_| words[random.below(words.len())].clone())
                    .collect()
            };
            let classes = names(5);
            let mut ids = names(2);
            ids.extend(["a", "b", "L1", "1", "2"].map(String::from));
            let mut page = Page {
                random: &mut random,
                words: &words,
                phrases: &phrases,
                snippets: &snippets,
                classes,
                ids,
                out: String::new(),
            };
            let top = page
                .random
                .pick(&["", "", "<main>", "<article>", "<div class=\"x\">"]);
            page.out.push_str(top);
            for _ in 0..1 + page.random.below(7) {
                let depth = 2 + page.random.below(4);
                page.node(depth);
            }
            page.out
        })
        .collect()
}

/// Where a word can make a difference to the text of a page. `@` stands for it, and `~` for it in hex digits.
///
/// Around most of them is what the rule needs beside the word, so that only the word decides.
const PLACES: &[&str] = &[
    // Names of what stands around the text.
    "<main>a<div class='@'>b</div></main>",
    "<@><button aria-controls=q aria-expanded=false>a</button></@><p>b</p><div id=q>c</div>",
    "<div id='@'>b</div>c",
    "<main>a<div class='x-@'>b</div><div class='@-x'>c</div><div class='x_@ y'>d</div></main>",
    "<main>a<div role='@'>b</div></main>",
    "<div role='@'>b<h1>c</h1></div>d",
    "<div @='x'>b</div><div @>c</div><div @='true'>d</div>",
    "<p>a<div aria-label='@'>b</div>",
    "<main><div class='@' role=alert>a</div><div class='x inactive @'>b</div></main>",
    // Boxes with links and buttons.
    "<main>a<div class='@'>b<a href=/x>c</a><a href=/y>d</a><input></div></main>",
    "<main>a<div aria-label='@'>b<a href=/x>c</a><a href=/y>d</a><input></div></main>",
    "<div class='@ rating'><a href=/x>c</a><input></div><div class='@ newsletter'><a href=/x>d</a><input></div>x",
    "<div class='@ share'><a href=/x>c</a><a href=/y>c</a></div><div class='@ social'><a href=/x>d</a><a href=/y>d</a></div>x",
    "<div class='@ article'><a href=/x>c</a><input></div><div class='@ sponsor'><a href=/x>d</a><a href=/y>d</a></div>x",
    "<div class='@ related'><p><a href=/x>c</a></div><div data-nosnippet class='@'><a href=/x>d</a></div>x",
    "<div class='@ related nocontent'><a href=/x>c</a></div><div class='@ related cards'><a href=/x>d</a></div>x",
    "<div class='newsletter widget'><input>a<@>b</@></div>x",
    "<@ class='newsletter widget'><input>a</@>x",
    "<section class='@'><a href=/x>about the first thing there is</a> and what is said of it by those who saw</section>x",
    "<section><h2>@</h2><a href=/x>about the first thing there is</a></section>x<article>a</article>",
    "<@><h2>Related stories</h2><a href=/x>about a thing</a></@>x<@ class=most-popular>b</@>",
    "<div><@>Related stories</@><a href=/x>about a thing</a></div>x",
    "<aside role='@'>a caveat that says more than one would think <a href=/x>b</a></aside>",
    "<main><p>a<aside role='@'>a caveat that says more than one would think <a href=/x>b</a></aside></main>",
    "<main><h2>a</h2><@ class=columns><ul><li><a href=/x>b</a><li><a href=/y>c</a><li><a href=/z>d</a></ul></@></main>",
    "<main><h2>a</h2><ul class='@'><li><a href=/x>b</a><li><a href=/y>c</a><li><a href=/z>d</a></ul></main>",
    "<@><a href=/x>b</a><a href=/y>c</a><a href=/z>d</a><a href=/x>b</a><a href=/y>c</a></@>x",
    "<div id='@'><p>a<div class=sidebar><a href=/x>b</a><a href=/y>c</a></div><center><a href=/x>b</a><a href=/y>c</a><a href=/z>d</a><a href=/x>b</a><a href=/y>c</a></center></div>",
    // Headers and forms.
    "<@>a<a href=/x>b</a></@><main>c</main>",
    "<header><h1>a</h1><@>b</@></header><main>c</main>",
    "<header><h1>a</h1><form role='@'>b</form></header><main>c</main>",
    "<main><form><input type=search>a<@>b</@></form><form><input type='@'>c</form><form><input type='@'><button>d</button></form></main>",
    "<form><@>b</@></form>x",
    "<@><input type=checkbox aria-haspopup=true>a</@>x<div><input type='@' aria-haspopup=true>b</div><div><input type=checkbox aria-haspopup='@'>b</div>",
    "<@><button aria-controls=q aria-expanded=false>a</button></@><main><p>b</main><div id=q>c</div>",
    // Manuals.
    "<div class=navheader><a href=x>@</a> <a href=y>Next</a></div><div class=navheader><a href=x>« @ »</a> <a href=y>Up</a></div>x",
    "<div class='@'><a href=x>Prev</a> <a href=y>Next</a></div><div id='@'><a href=x>Prev</a> <a href=y>Next</a></div>x",
    "<table summary='@'><tr><td><a href=x>Prev</a></td><td><a href=y>Next</a></td></tr></table>",
    "<table summary=navigation><tr><td><a href=x>Prev</a></td><td><a href=y>Next</a><@>a</@></td></tr></table>",
    "<@ class=navheader><a href=x>Prev</a> <a href=y>Next</a></@>x<div class=navheader><a href=x>Prev</a> <a href=y>Next</a><@>a</@></div>",
    "<@ class='navheader' role='@'><a href=x>Prev</a> <a href=y>Next</a></@>x",
    "<@><table><tr><td><a href=/1>a</a>|<a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>login</a></td></tr></table></@>",
    "<main><header>x</header><table><tr><td><a href=/1>a</a><b>|</b><a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>@</a></td></tr></table>y</main>",
    "<body><@>x</@><table><tr><td><a href=/1>a</a><b>|</b><a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>login</a></td></tr></table>",
    "<body><div class='@'>x</div><table><tr><td><a href=/1>a</a><b>|</b><a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>login</a></td></tr></table>",
    "<body><table><tr><td><a href=/1>a</a><b>|</b><a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>login</a><@>x</@></td></tr></table>",
    // Wikis.
    "<div class='@' id=catlinks>a</div><div class=catlinks id='@'>b</div><@ class=catlinks id=catlinks>c</@><div class=catlinks><b class='@'>d</b></div>x",
    "<div class=catlinks id=catlinks>a<@>b</@></div><div class=catlinks><a href='@'>c</a></div>x",
    "<p>x<a href='?action=edit'><img src=/OOjs_UI_icon_edit.svg alt='@'></a><a href='/wiki/Edit'><img src='/@'></a><a href='@'><img src=/OOjs_UI_icon_edit.svg></a>",
    "<p>x<a href='?@'><img src=/OOjs_UI_icon_edit.svg></a><a href='?action=edit'>@</a><a href=/x><img class='@' src=/OOjs_UI_icon_edit.svg></a>",
    "<p>x<a href='?action=edit'><img src=/OOjs_UI_icon_edit.svg><@>a</@></a>",
    "<@ class=noprint><a href=/wiki/Help:X>a</a></@><div class='@'><a href=/wiki/Help:X>a</a></div><div class=noprint><a href='@'>a</a></div>x",
    "<div class=noprint><a href=/wiki/Help:X>a</a><@></@></div><div class=noprint><a href=/wiki/Help:X>a</a>@</div>x",
    "<@><li><a href=/edit/a.md>a</a></li><li><a href=/issues/new>b</a></li></@>x<ul><li><a href='/edit/a@'>a</a></li><li><a href='/@'>b</a></li></ul>",
    "<div class='@'>search shortcut <kbd>cmd</kbd></div><@ class=search>search shortcut <kbd>cmd</kbd></@><div class=search>search shortcut <kbd>@</kbd></div><div class=search>@ <kbd>cmd</kbd></div>x",
    // Pictures.
    "<table><tr><td><img src='https://camo.githubusercontent.com/~/~'></td></tr></table>",
    "<table><tr><td><img src='https://@/x.png'></td></tr></table><table><tr><td><img src='https://a.@/x.png?@'></td></tr></table>",
    "<table><tr><td><img src='https://@/687474703a2f2f782f6261646765'></td></tr></table>",
    "<table><tr><td><img src=/x alt='@'></td></tr></table><table><tr><td><img src=/x alt='my @'></td></tr></table>",
    "<table><tr><td><img src=/x role='@'></td></tr></table><table><tr><td><img @='https://gravatar.com/x'></td></tr></table>",
    "<table><tr><td><@><img alt src=/x></@></td></tr></table><table><tr><td><@><img src=https://gravatar.com/x></@></td></tr></table>",
    // Links and buttons.
    "<p>one two three <a href='?@=1'>a</a><p>one two three <a href='?@=1'>a</a><p>one two three <a href='?@=1'>a</a><p>one two three <a href='?@=1'>a</a><p>one two three <a href='?@=1'>a</a>",
    "<p>one two three <a href='?do=@'>a</a><p>one two three <a href='?do=@'>a</a><p>one two three <a href='?do=@'>a</a><p>one two three <a href='?do=@'>a</a><p>one two three <a href='?do=@'>a</a>",
    "<p>one two three <a href='?reply=1&@=1'>a</a><p>one two three <a href='?reply=1&@=1'>a</a><p>one two three <a href='?reply=1&@=1'>a</a><p>one two three <a href='?reply=1&@=1'>a</a><p>one two three <a href='?reply=1&@=1'>a</a>",
    "<p>one two three <a href='?act=un@'>a</a><p>one two three <a href='?act=un@'>a</a><p>one two three <a href='?act=un@'>a</a><p>one two three <a href='?act=un@'>a</a><p>one two three <a href='?act=un@'>a</a>",
    "<p>one two three <a href='@'>a</a><p>one two three <a href='@'>a</a><p>one two three <a href='@'>a</a><p>one two three <a href='@'>a</a><p>one two three <a href='@'>a</a>",
    "<p>so<@><a href=#c>a</a></@><p>so<@><a href=#c>a</a></@><p>so<@><a href=#c>a</a></@><p>so<@><a href=#c>a</a></@><p>so<@><a href=#c>a</a></@>",
    "<p><a href=#c><@>a</@></a><p><a href=#c><@>a</@></a><p><a href=#c><@>a</@></a><p><a href=#c><@>a</@></a><p><a href=#c><@>a</@></a>",
    "<p><@>so</@><a href=#c>a</a><p><@>so</@><a href=#c>a</a><p><@>so</@><a href=#c>a</a><p><@>so</@><a href=#c>a</a><p><@>so</@><a href=#c>a</a>",
    "<p>one two three <button type='@'>a</button><@>b</@><p>one two three <button type='@'>a</button><@>b</@><p>one two three <button type='@'>a</button><@>b</@>",
    "<p>one two three <button @='/x'>a</button><p>one two three <button @='/x'>a</button><p>one two three <button @='/x'>a</button>",
    "<p>one two three <a href='?action=@&@=1'>a</a><p>one two three <a href='?action=@&@=1'>a</a><p>one two three <a href='?action=@&@=1'>a</a><p>one two three <a href='?action=@&@=1'>a</a><p>one two three <a href='?action=@&@=1'>a</a>",
    "<p>one two three <a href='?@'>a</a><p>one two three <a href='?@'>a</a><p>one two three <a href='?@'>a</a><p>one two three <a href='?@'>a</a><p>one two three <a href='?@'>a</a>",
    "<table><tr><td class=default><span class=actions><a href='@?x'>hide</a> | <a href='/hide?x'>@</a></span></td></tr></table>x",
    "<table><tr><td class=default><span class='@'><a href='hide?x'>hide</a> | x</span></td></tr></table>x",
    "<table><tr><td><@ class=actions>|<a href=/y>y</a></@></td></tr></table>x",
    "<table><tr><td class='@' indent=1></td><td class='@'>a <span class=actions><a href='hide?x'>hide</a></span></td><td class=default>b</td></tr></table>x",
    "<table class='@'><tr><td>a</td><td>b <span class=actions><a href='hide?x'>hide</a></span></td></tr></table>x",
    "<table><tr><td>x<table><tr><td class='@'>a</td><td>b <span class=actions><a href='hide?x'>hide</a></span></td></tr></table></td></tr></table>x",
    "<table><tr><td><@>c</@></td><td></td></tr><tr><td><@></@></td><td>b <span class=actions><a href='hide?x'>hide</a></span></td></tr></table>x",
    "<table><tr><td><@>c</@></td><td>b <span class=actions><a href='hide?x'>hide</a></span></td></tr></table>x",
    "<table><@>c</@><tr><td>b <span class=actions><a href='hide?x'>hide</a></span></td></tr></table>x",
    "<p>a<button>@</button><p>b<button>copy <span>@</span></button><p>c<button role='@'>copy page</button><p>d<button type='@'>copy page</button>",
    "<p>a<button>copy page<@>b</@></button><@><button>copy page</button></@>x<p>c<button @=x>copy page</button>",
    "<p>a<a href=#b>@</a> b<@><a href=#b>skip to b</a></@>c<div><@><a href=#b>skip to b</a></@></div>",
    "<div><a href=#b>skip to b</a><@>a</@></div>",
    "<p>a<a href=#b class='@'>#</a><p>a<a href=#b class='@'>§</a><p>a<a href=#b class='x' id='@'>#</a>",
    "<p>a<a href=#b class='@'></a><p>b<a href=#c class='@'>x</a><@>c<a href=#b>#</a></@>",
    "<p>a<@><i aria-hidden=true>x</i>[-]</@><p>b<span><i aria-hidden=true>x</i>|<@>[+]</@></span>",
    // Code.
    "<div><@><button>a</button></@><pre>b</pre></div>",
    "<@><button>a</button><pre>b</pre></@>",
    "<div><div role='@'><button>a</button></div><pre>b</pre></div><div role='@'><button>a</button><pre>b</pre></div>",
    "<div><div><button>a</button><@>c</@></div><pre>b</pre></div><div><div class='@'>c<button>a</button></div><pre>b</pre></div>",
    "<div><div role='@'>a</div><pre>b</pre></div><pre><@>a</@><i role='@'>c</i><i class='@'>d</i>b</pre>",
    "<body><button>a</button><pre>b</pre>c",
    "<table><tr><td class='@'><pre>1\n2</pre></td><td><pre>a\nb</pre></td></tr></table><div class='@'><span>1</span><span>2</span></div><pre>a\nb</pre>",
    "<table><tr><td @=1><pre>1\n2</pre></td><td><pre>a\nb</pre></td></tr></table><pre><i class='@'>1</i>a</pre><pre><i class='@'>a</i><i class='@'>b</i></pre><pre><@>a</@><@>b</@></pre>",
    // Icons.
    "<table><tr><td>a</td><td><svg aria-label='@'></svg></td></tr></table><table><tr><td>a</td><td><svg width=9 title='@'></svg></td></tr></table>",
    "<table><tr><td>a</td><td><i role=img aria-label='@'></i></td></tr></table><table><tr><td>a</td><td><i role='@' aria-label=yes></i></td></tr></table>",
    "<table><tr><td>a</td><td><svg width=9 @=yes></svg></td></tr></table><table><tr><td>a</td><td><svg aria-label=yes></svg><@></@></td></tr></table>",
    "<table><tr><td>a</td><td><svg width=9 role='@' aria-label=yes></svg></td></tr></table><table><tr><td>a</td><td><@><svg width=9 aria-label=yes></svg></@></td></tr></table>",
    "<div data-grid><div data-grid-cell>R</div><div data-grid-cell data-column=a>1</div><div data-grid-cell data-column=b><svg class='@'></svg></div><div data-grid-cell>S</div><div data-grid-cell data-column=a>1</div><div data-grid-cell data-column=b><svg aria-label='@'></svg></div></div>",
    "<div data-grid><div data-grid-cell>R</div><div data-grid-cell @=a>1</div><div data-grid-cell @=b><svg></svg></div><div data-grid-cell>S</div><div data-grid-cell @=a>1</div><div data-grid-cell @=b>x</div></div>",
    "<svg class='@'><text>one two</text><text>three</text><text>four</text></svg><svg class='@x'><text>one two</text><text>three</text><text>four</text></svg><svg class='x@'><text>one two</text><text>three</text><text>four</text></svg>",
    "<svg><@>one two</@><text>one</text><text>two</text><text>three and four</text></svg><svg><@><text>one two</text></@><text>three</text><text>four</text></svg>",
    "<svg><text>one two<@>three</@>four</text></svg><svg aria-label=L><text>one<@>two</@></text></svg><svg role='@'><text>one two</text><text>three</text><text>four</text></svg>",
    // Tables of other elements, which show in what their icons say.
    "<div role='@'><div role=row><i role=cell>a</i><i role=cell>b</i></div><div role=row><i role=cell>c</i><i role=cell><svg width=9 aria-label=yes></svg></i></div></div>",
    "<div role=table><div role='@'><div role=row><i role=cell>a</i><i role=cell>b</i></div></div><div role='@'><i role=cell>c</i><i role=cell><svg width=9 aria-label=yes></svg></i></div></div>",
    "<div role=table><div role=row><i role='@'>a</i><i role='@'>b</i></div><div role=row><i role=cell>c</i><i role='@'><svg width=9 aria-label=yes></svg></i></div></div>",
    "<div role=table><div role=row><i role=cell>a<@>x</@></i><i role=cell>b</i></div><div role=row><i role=cell @=1>c<b role='@'>x</b></i><i role=cell><svg width=9 aria-label=yes></svg></i></div></div>",
    "<div role=table><@><div role=row><i role=cell>a</i><i role=cell>b</i></div></@><div role=row><i role=cell>c</i><i role=cell><svg width=9 aria-label=yes></svg></i></div></div>",
    // Notices about old versions.
    "<main><div class='version @ inactive'>a</div><div class='@ warning inactive'>b</div><div class='version-@ hidden'>c</div><div class='@-warning hidden'>d</div><div class='version-warning @'>e</div></main>",
    "<main><div class='version-warning inactive' role='@'>a</div><@ class='version-warning inactive'>b</@><div class='version-warning inactive' @=x>c</div></main>",
    // Formulas.
    "a <math><mi>@</mi></math><math><mo>@</mo></math><math><mn>@</mn></math><math><@><mi>x</mi></@></math><math class='@'><semantics><mi>x</mi><annotation encoding=application/x-tex>y</annotation></semantics></math>",
    "a <@><math><semantics><mi>x</mi><annotation encoding=application/x-tex>y</annotation></semantics></math></@><b class='@'><math><semantics><mi>x</mi><annotation encoding=application/x-tex>y</annotation></semantics></math></b>",
    "a <math><mfrac @=1><mi>x</mi><mi>y</mi></mfrac></math><math><mtable @=1><mtr><mtd @=1><mi>x</mi></mtd></mtr></mtable></math><math><semantics><annotation encoding='@'>y</annotation></semantics></math>",
    // Scripts.
    "<main><!--@--><template id='B:0'></template>a<!--/$-->b<!--@-->c</main><div hidden id='S:0'>d</div><script type='@'>$RC('B:0','S:0')</script>",
    "<main><!--$?--><template id='B:0'></template><!--@-->a<!--/$-->b<!--/$-->c</main><div hidden id='S:0'>d</div><script>$RC('B:0','S:0')</script>",
    // Numbers that are there twice.
    "<p><span class='@'>5</span><span aria-hidden=true>5</span><p><span class=sr-only>5</span><span aria-hidden=true>5<@></@></span>",
    "<p><span class=sr-only>5</span><span aria-hidden=true>5<i role='@'></i><i @=1></i></span><p><span class=sr-only>5@</span><span aria-hidden=true>5@</span>",
    "<table><tr><td>a</td><td><span class='@'>b</span></td></tr></table>",
    // Styles.
    "<p style='@'>a<p style='@:none'>b<p style='@:0;overflow:hidden'>c<p style='@:hidden'>d<p style='overflow:hidden;height:0;@:1px'>e",
    "<p style='display:@'>a<p style='visibility:@'>b<p style='position:@;left:-9999px'>c<p style='overflow:@;height:0'>d<p style='position:absolute;clip:@'>e",
    "<div style='background:white'><p style='color:@'>a<p style='color:@;background-color:white'>b<p style='color:@;background:@'>c</div>",
    "<p style='transform:@(0)'>a<p style='position:absolute;clip-path:@(50%)'>b<p style='font-size:0@'>c<p style='position:absolute;left:-9999@'>d<p style='opacity:0@'>e",
    "<style>@media @{.a{display:none}}@media (@){.b{display:none}}@media (@:1px){.c{display:none}}</style><p class=a>a<p class=b>b<p class=c>c",
    "<style>@media not @{.a{display:none}}@media @,x{.b{display:none}}@media x,@{.c{display:none}}</style><p class=a>a<p class=b>b<p class=c>c",
    "<style media='@'>.a{display:none}</style><style media='not @'>.b{display:none}</style><style type='@'>.c{display:none}</style><p class=a>a<p class=b>b<p class=c>c",
    "<p class='is-hidden@'>a<p class='hidden@'>b<p class='hidden @'>c<p class='@hidden'>d<p class='is-hidden-@'>e<p class='hidden-@'>f<p class='@-hidden'>g<p class='x @:hidden'>h<p class='hidden @:block'>i",
    "<style>@@ x{.a{display:none}}@@{.b{display:none}}.c:@{display:none}@.c{display:none}</style><p class=a>a<p class=b>b<p class=c>c",
    // Tables and boxes that are there twice.
    "<div class='hidden md:@'>a</div><div class=md:hidden>a</div><p><div class='hidden @:block'>b</div><div class=@:hidden>b</div>",
    "<table class='hidden md:table'><tr><td>a<@>b</@></td></tr></table><table class=md:hidden><tr><td>a<@>b</@></td></tr></table>",
    "<table class='hidden md:table'><tr><td @=x>a</td></tr></table><table class=md:hidden><tr><td @=x>a</td></tr></table>",
    "<div class='hidden md:block'><@>a</@><p>b</div><div class=md:hidden><@>a</@><p>b</div>",
    "<div class='hidden md:block'><svg @=1><path @=1/></svg><p>a</p><p>b</div><div class=md:hidden><svg @=1><path @=1/></svg><p>a</p><p>b</div>",
    "<div class='hidden md:block'><svg><@/></svg><p>a</p><p>b</div><div class=md:hidden><svg><@/></svg><p>a</p><p>b</div>",
    "<div class='hidden md:block'><p>a</p><p>b</div><div class=md:hidden><p @=x>a</p><p>b</div>",
    "<div class='hidden md:block'><p @=x>a</p><p>b</div><div class=md:hidden><p @=x>a</p><p>b</div>",
    "<@ class='hidden md:block'>a</@><@ class=md:hidden>a</@>",
    "<div class='hidden md:block'><div><div>A</div><div>B</div></div><div><h3>P</h3><div><b>r</b><p>1</p><p>2</p></div><div><b>s</b><p>1</p><p>2</p></div></div></div><div class=md:hidden><label for=q>@</label><select id=q><option>A</option><option>B</option></select><div><h3>P</h3><div><b>r</b><p>1</p></div><div><b>s</b><p>1</p></div></div></div>",
    "<div class='hidden md:block'><table><tr><th>x</th><th><h3>A</h3></th></tr><tr id=s-desktop><th colspan=2>S</th></tr><tr><th>r</th><td>1<@></@></td></tr></table></div><div class=md:hidden><h2>A</h2><table id=s-mobile><caption>S</caption><thead><tr><th class=sr-only>f</th><th class=sr-only>g</th></tr></thead><tbody><tr><th>r</th><td>1<@></@></td></tr></tbody></table></div>",
];

/// The strings that a rule may look for.
fn words(strings: impl Iterator<Item = String>) -> BTreeSet<String> {
    strings
        .filter(|text| {
            (1..=48).contains(&text.len()) && !text.contains(['<', '>', '\'', '\n', '\0', '{'])
        })
        .collect()
}

/// Each word of some Rust files and each tag, in each of those places.
pub fn placed(strings: impl Iterator<Item = String>) -> Vec<String> {
    let mut words = words(strings);
    words.extend(TAGS.iter().map(|tag| tag.to_string()));
    let hex = |text: String| {
        text.bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let mut cases = Vec::new();
    for word in &words {
        for place in PLACES {
            // As a tag or an attribute, it has to be one word.
            let is_name = place.contains("<@") || place.contains(" @=") || place.contains(" @>");
            if is_name && word.contains([' ', '"', '/', '=']) {
                continue;
            }
            let place = place.replace("@media", "\0media").replace("@@", "\0@");
            let page = place.replace('~', &hex(format!("https://{word}/")));
            cases.push(page.replace('@', word).replace('\0', "@"));
        }
    }
    cases
}

/// Every property with every value, with others that it needs or that contradict it, and media queries and
/// selectors in pairs.
pub fn styles() -> Vec<String> {
    const MORE_VALUES: &[&str] = &[
        "rgba(255,255,255,.99)",
        "rgba(255,255,255,.989)",
        "rgba(9,9,9,.01)",
        "rgba(9,9,9,.011)",
        "rgb(247,247,247)",
        "rgb(246,255,255)",
        "rgb(255 255 255 / 99%)",
        "rgba(255,255,255)",
        "rgb(1,2)",
        "#ffffffFC",
        "#fffffffd",
        "hsl(0 0% 100%)",
        "-999.9px",
        "-1000em",
        "-1000",
        "-100rem",
        "-99em",
        "-1000%",
        "-100vw",
        "-200vh",
        "1e-9px",
        "0 0",
        "0.0",
        "0rem",
        "00",
        "0x",
        "rect(0px,0px 0px,0px)",
        "rect(0,0,0)",
        "rect(0,0,0,1px)",
        "RECT(0 0 0 0)",
        "inset(100%)",
        "inset(49%)",
        "INSET(50%)",
        "circle(0px at 1px)",
        "circle(1px)",
        "scale(1,0)",
        "scale3d(1,1,0)",
        "scale3d(1,0,1)",
        "scaleX(0.0)",
        "scaleX(1) scaleY(0)",
        "translate(0)",
        "matrix(0,1,0,0,1,1)",
        "matrix(0,0,1,1)",
        "scale(0",
        "x scale(0)",
        "scale(a,0)",
        "scale-x(0)",
        "scale (0)",
        "hidden auto",
        "sticky",
        "TEXT",
        "none!x",
        "url(x;y) none",
        "none /* x */",
        "\"none\"",
    ];
    const AROUND: &[&str] = &[
        "@",
        "overflow:hidden;@",
        "@;overflow-x:hidden",
        "@;overflow-y:hidden",
        "position:absolute;@",
        "@;position:fixed",
        "color:#fff;@",
        "background:#fff;@",
        "background-color:white;@",
        "color:transparent;@",
        "overflow:hidden;height:0;@",
        "overflow:hidden;width:0;@",
        "@;overflow:visible",
        "position:absolute;left:-9999px;@",
        "display:none;@",
        "display:none!important;@",
        "@!important;display:block;visibility:visible;overflow:visible;color:red;opacity:1",
        "@!important;overflow:hidden!important;height:1px;width:1px;color:#fff;background:#fff",
        "@;overflow-x:visible;height:0",
        "visibility:hidden!important;overflow-y:hidden!important;overflow:visible;@",
        "opacity:0;@",
    ];
    let mut cases = Vec::new();
    for name in PROPERTIES {
        for value in VALUES.iter().chain(MORE_VALUES) {
            let one = format!("{name}:{value}").replace('"', "&quot;");
            let mut page = String::new();
            for (n, around) in AROUND.iter().enumerate() {
                let style = around.replace('@', &one);
                write!(page, "<p style=\"{style}\">{n}</p><table><tr><td><img src=/x style=\"{style}\"></table>").unwrap();
            }
            cases.push(page);
            let mut sheet = String::new();
            let mut page = String::new();
            for (n, around) in AROUND.iter().enumerate() {
                let style = around.replace('@', &format!("{name}:{value}"));
                write!(sheet, ".a{n}{{{style}}}p#b{n}{{{style}}}").unwrap();
                write!(
                    page,
                    "<p class=a{n} style=\"display:block\">{n}</p><p id=b{n} class=a0>{n}</p>"
                )
                .unwrap();
            }
            cases.push(format!(
                "<style>{sheet}</style>{page}<svg><foreignObject><p class=a0>x"
            ));
        }
    }

    const QUERIES: &[&str] = &[
        "all",
        "screen",
        "print",
        "speech",
        "x",
        "",
        "(min-width:1920px)",
        "(min-width: 1920.5px)",
        "(max-width:1920px)",
        "(max-width:1919px)",
        "(min-width:120em)",
        "(min-width:121rem)",
        "(min-height:1080px)",
        "(max-height:1079px)",
        "(width>=1920px)",
        "(width > 1920px)",
        "(width<1920px)",
        "(width <= 1920px)",
        "(width = 1920px)",
        "(1px<width<2px)",
        "(400px <= width <= 1920px)",
        "(1080px > height)",
        "(height>0)",
        "(width>1)",
        "(width>x)",
        "(width<height)",
        "(min-device-width:1px)",
        "(orientation:landscape)",
        "(orientation: portrait)",
        "(hover)",
        "(hover:none)",
        "(color)",
        "(monochrome)",
        "(prefers-color-scheme:dark)",
        "(prefers-color-scheme: light)",
        "(scripting:none)",
        "(scripting: enabled)",
        "(update:none)",
        "(min-resolution:2dppx)",
        "(pointer:coarse)",
        "((min-width:1px))",
        "(not (min-width:1px))",
        "(min-width:1px",
        "min-width:1px",
        "(MIN-WIDTH:1PX)",
        "(min-width:0)",
        "(min-width:50%)",
        "(prefers-reduced-motion:reduce)",
        "(display-mode:standalone)",
        "(any-hover:hover)",
        "(aspect-ratio:1/1)",
    ];
    let query = |text: String| {
        format!("<style>@media {text}{{.a{{display:none}}}}</style><p class=a>a<p>b<style media=\"{text}\">.c{{display:none}}</style><p class=c>c")
    };
    for a in QUERIES {
        for before in [
            "",
            "not ",
            "only ",
            "NOT ",
            "not all and ",
            "only screen and ",
            "screen and not ",
        ] {
            cases.push(query(format!("{before}{a}")));
        }
        for b in QUERIES {
            for between in [" and ", " or ", ", ", " AND ", " and (not ", "and"] {
                let end = if between.ends_with("(not ") { ")" } else { "" };
                cases.push(query(format!("{a}{between}{b}{end}")));
                cases.push(query(format!("({a}{between}{b}{end})")));
            }
        }
    }

    const SELECTORS: &[&str] = &[
        ".a",
        "#i",
        "p",
        "*",
        "p.a",
        ".a.b",
        ".b.a",
        "p#i.a",
        ".A",
        "P.a",
        ".a:hover",
        ".a::before",
        ".a:not(.c)",
        "[x]",
        ".a[x]",
        ".b .a",
        ".b>.a",
        "p .a",
        ".a,.c",
        ".c,",
        ",.a",
        "",
        ".",
        "#",
        ".a\\:b",
        ".md\\:a",
        "\\.a",
        ".a/**/",
        "a",
        "div.a",
        ".a-b",
        "._a",
        ".é",
        ".a:first-child",
        ":root",
        "html",
        "body",
        "@.a",
        "&.a",
        ".a{",
        "p.a.b.a",
        "#i#i",
    ];
    const RULES: &[&str] = &[
        "display:none",
        "display:block",
        "display:none!important",
        "display:block!important",
        "opacity:0",
        "",
        "x",
        "display:none;display:block",
        ".a{display:none}",
        "color:red}p{display:none",
    ];
    for a in SELECTORS {
        for b in SELECTORS {
            let sheet = |first: &str, second: &str| {
                format!(
                    "<style>{a}{{{first}}}{b}{{{second}}}</style><p class='a b' id=i x>1<p class=a>2<p class=c>3<p id=i>4\
                     <p class='md:a a:b A' x=y>5<div class='b a'>6<p class=a>7</div><p class='é a-b _a'>8"
                )
            };
            cases.push(sheet(RULES[0], RULES[1]));
            cases.push(sheet(RULES[2], RULES[1]));
        }
        for first in RULES {
            for second in RULES {
                cases.push(format!(
                    "<style>{a}{{{first}}}</style><style>/* {{ */ .a{{{second}}} <!-- p{{x:y}} --></style><p class='a b' id=i x>1<p class=c>3"
                ));
            }
        }
    }
    cases
}

/// One box with so many bytes of the same child, for each word of some Rust files and each tag. A rule that reads
/// all neighbours of a child again for every child shows up here.
pub fn crowds(strings: impl Iterator<Item = String>, size: usize) -> Vec<String> {
    const CHILDREN: &[&str] = &[
        "<a href=#a>@</a>",
        // Many rules only look at how a text starts.
        "<a href=#a>@x</a>",
        "<a href=/a>@x</a> ",
        "<button>@</button>",
        "<p>@</p>",
        "<div class=\"@\">x</div>",
        "<li id=\"@\"><a href=/a>x</a></li>",
    ];
    let of_words = words(strings)
        .into_iter()
        .flat_map(|word| CHILDREN.iter().map(move |child| child.replace('@', &word)));
    let of_tags = TAGS.iter().map(|tag| format!("<{tag}>x</{tag}>"));
    of_words
        .chain(of_tags)
        .map(|child| format!("<div>{}</div>", child.repeat(size / child.len())))
        .collect()
}

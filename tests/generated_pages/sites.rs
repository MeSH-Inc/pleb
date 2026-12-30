//! Pages with what real sites have around their text: menus, teasers, buttons, and tables that are there twice.
//!
//! Each part is made the way that pleb looks for it, with sizes around pleb's limits. Then a few words or tags
//! of some parts are changed, so that they are nearly what it looks for.

use std::fmt::Write as _;

use super::made::Random;

const LETTERS: &str =
    "the soft ground bends where rivers go and towns follow them slowly for water ";
const CELLS: &[&str] = &[
    "Yes",
    "No",
    "10 GB",
    "25",
    "$5",
    "Unlimited",
    "Hours",
    "Storage",
    "Read",
    "Write",
    "",
    "-",
    "é",
    "a b",
];
const PLANS: &[&str] = &["Free", "Basic", "Pro", "Team", "Enterprise"];
const SIZES: &[&str] = &["sm", "md", "lg", "xl", "2xl", "xs", "3xl"];
const SHOWN: &[&str] = &[
    "block",
    "table",
    "grid",
    "flex",
    "contents",
    "inline-block",
    "x",
];

struct Site<'a> {
    random: &'a mut Random,
}

impl Site<'_> {
    fn chance(&mut self, one_in: usize) -> bool {
        self.random.below(one_in) == 0
    }

    fn pick(&mut self, from: &[&'static str]) -> &'static str {
        self.random.pick(from)
    }

    /// One of the numbers, or one more or less.
    fn near(&mut self, limits: &[usize]) -> usize {
        (self.random.pick(limits) + self.random.below(3)).saturating_sub(1)
    }

    /// So many bytes without spaces.
    fn words(&mut self, size: usize) -> String {
        let mut out = String::new();
        let mut left = size;
        for c in LETTERS
            .chars()
            .cycle()
            .skip(self.random.below(LETTERS.len()))
        {
            if left == 0 {
                break;
            }
            left -= usize::from(c != ' ');
            out.push(c);
        }
        match self.random.below(6) {
            0 => out + ".",
            1 => {
                let (sign, count) = (self.random.pick(&[", ", "，", "、"]), self.near(&[9, 10]));
                out.replacen(' ', sign, count)
            }
            _ => out,
        }
    }

    fn name(&mut self) -> String {
        let size = self.near(&[4, 8, 12, 20, 24, 31]);
        self.words(size)
    }

    fn links(&mut self, count: usize, before: &str, after: &str) -> String {
        (0..count)
            .map(|n| {
                let name = self.name();
                let href = self.pick(&[
                    "/a",
                    "/b?c=d",
                    "#top",
                    "https://example.com/",
                    "/wiki/Help:X",
                    "",
                ]);
                format!("{before}<a href=\"{href}{n}\">{name}</a>{after}")
            })
            .collect()
    }

    fn paragraphs(&mut self) -> String {
        (0..1 + self.random.below(4))
            .map(|_| {
                let size = self.near(&[20, 60, 100, 150, 180, 240, 300, 600]);
                let text = self.words(size);
                match self.random.below(6) {
                    0 => format!("<div><p>{text}</p></div>"),
                    1 => format!("<p>{text} <a href=\"#x\">more</a> {text}</p>"),
                    2 => format!("<h2>Part</h2><p>{text}</p>"),
                    3 => format!("<div>{text}</div>"),
                    _ => format!("<p>{text}</p>"),
                }
            })
            .collect()
    }

    /// Changes a few words or tags.
    fn spoil(&mut self, html: String) -> String {
        if self.chance(2) {
            return html;
        }
        let mut parts: Vec<String> = Vec::new();
        for part in html.split_inclusive('>') {
            let (text, tag) = part.split_at(part.find('<').unwrap_or(part.len()));
            parts.extend(
                [text, tag]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .map(String::from),
            );
        }
        for _ in 0..1 + self.random.below(2) {
            if parts.is_empty() {
                break;
            }
            let at = self.random.below(parts.len());
            let is_tag = parts[at].starts_with('<');
            match self.random.below(7) {
                0 => {
                    parts.remove(at);
                }
                1 => parts.insert(at, parts[at].clone()),
                2 => {
                    let other = self.random.below(parts.len());
                    parts.swap(at, other);
                }
                3 => parts.insert(
                    at,
                    self.pick(&[
                        "x",
                        " ",
                        "<b>",
                        "</b>",
                        "<br>",
                        "<!--x-->",
                        "<svg/>",
                        "|",
                        "<caption>x</caption>",
                        "<i hidden>x</i>",
                        "<table></table>",
                        "<script>x</script>",
                        "<img src=/x>",
                        "<select><option>x</select>",
                    ])
                    .into(),
                ),
                4 if is_tag && !parts[at].starts_with("</") => {
                    let more = self.pick(&[
                        " id=q>",
                        " title=x>",
                        " role=button>",
                        " class=hidden>",
                        " hidden>",
                        " aria-label=x>",
                        " colspan=2>",
                        " rowspan=2>",
                        " role=note>",
                        " aria-hidden=true>",
                        " data-x>",
                        " href=/x>",
                        " class='md:hidden'>",
                        " aria-label=>",
                        " type=button>",
                        " style='display:none'>",
                        " class=related>",
                        " role=main>",
                        " class='col-span-2'>",
                    ]);
                    let end = parts[at].trim_end_matches(['>', '/']).len();
                    parts[at].truncate(end);
                    parts[at].push_str(more);
                }
                5 if is_tag => {
                    let from = self.pick(&["div", "td", "th", "p", "span", "a", "h3", "table"]);
                    let to = self.pick(&[
                        "div", "td", "th", "p", "span", "a", "button", "section", "h1", "nav", "li",
                    ]);
                    parts[at] = parts[at].replacen(from, to, 1);
                }
                _ if !is_tag => parts[at] = self.pick(CELLS).into(),
                _ => {}
            }
        }
        parts.concat()
    }

    fn cell(&mut self) -> &'static str {
        self.pick(CELLS)
    }

    /// Two parts of a page of which a class shows one at a time. The first is the wide one.
    fn turns(&mut self, tag: &str, wide: &str, narrow: &str) -> String {
        let size = self.pick(SIZES);
        let other = if self.chance(8) {
            self.pick(SIZES)
        } else {
            size
        };
        let shown = self.pick(SHOWN);
        let (wide, narrow) = (self.spoil(wide.into()), self.spoil(narrow.into()));
        let more = self.pick(&["", "", "", "", "", "", " hidden", " id=x", " sm:hidden"]);
        let mut wide = format!("<{tag} class=\"hidden {size}:{shown}\">{wide}</{tag}>");
        if tag != "table" && self.chance(4) {
            wide = format!("<div>{wide}</div>");
        }
        let narrow = format!("<{tag} class=\"x {other}:hidden{more}\">{narrow}</{tag}>");
        let between = self.pick(&["", "", " ", "<!--x-->", "<p>x</p>"]);
        if self.chance(2) {
            wide + between + &narrow
        } else {
            narrow + between + &wide
        }
    }

    /// A table with a header, and either the same again or a pair of cells for each of its cells.
    fn table_twice(&mut self) -> String {
        let (width, height) = (1 + self.random.below(4), 1 + self.random.below(4));
        let has_corner = self.chance(2);
        let has_note = self.chance(2);
        let names: Vec<String> = (0..width)
            .map(|n| {
                if n == 0 && has_corner {
                    String::new()
                } else {
                    format!("Name {n}")
                }
            })
            .collect();
        let rows: Vec<Vec<&str>> = (0..height)
            .map(|_| (0..width).map(|_| self.cell()).collect())
            .collect();
        let mut wide = String::from("<tr>");
        for name in &names {
            write!(wide, "<th>{name}</th>").unwrap();
        }
        wide.push_str("</tr>");
        if has_note {
            wide.push_str("<tr><td>note</td></tr>");
        }
        for row in &rows {
            wide.push_str("<tr>");
            for (n, cell) in row.iter().enumerate() {
                let more = if n == 0 && has_corner && self.chance(3) {
                    "<br>more"
                } else {
                    ""
                };
                let link = self.chance(8);
                let cell = if link {
                    format!("<a href=/x>{cell}</a>")
                } else {
                    cell.to_string()
                };
                write!(wide, "<td>{cell}{more}</td>").unwrap();
            }
            wide.push_str("</tr>");
        }
        let mut narrow = String::new();
        if self.chance(3) {
            narrow = wide.clone();
        } else {
            let column = self.random.below(width);
            let renamed = if self.chance(3) {
                self.pick(&[" (each)", "x", " or so"])
            } else {
                ""
            };
            for (y, row) in rows.iter().enumerate() {
                for (x, cell) in row.iter().enumerate() {
                    let name = if names[x].is_empty() {
                        "Size"
                    } else {
                        &names[x]
                    };
                    let more = if y > 0 && x == column { renamed } else { "" };
                    let note = if has_note && x == 0 && y == 0 {
                        "note"
                    } else {
                        ""
                    };
                    write!(
                        narrow,
                        "<tr><th>{name}{more}</th><td>{cell}{note}</td></tr>"
                    )
                    .unwrap();
                }
            }
        }
        if self.chance(2) {
            return self.turns("table", &wide, &narrow);
        }
        self.turns(
            "div",
            &format!("<table>{wide}</table>"),
            &format!("<table>{narrow}</table>"),
        )
    }

    /// A table of plans with sections, and one table for each section of one plan.
    fn sections_twice(&mut self) -> String {
        let width = 1 + self.random.below(3);
        let plan = self.random.below(width);
        let mut wide = String::from("<table><tr><th>Mode</th>");
        for name in &PLANS[..width] {
            write!(wide, "<th><h3>{name}</h3></th>").unwrap();
        }
        wide.push_str("</tr>");
        let mut narrow = format!("<h2>{}</h2>", PLANS[plan]);
        for section in 0..1 + self.random.below(3) {
            write!(
                wide,
                "<tr id=\"s{section}-desktop\"><th colspan=4>Part {section}</th></tr>"
            )
            .unwrap();
            write!(
                narrow,
                "<table id=\"s{section}-mobile\"><caption>Part {section}</caption><thead><tr><th class=sr-only>A</th>\
                 <th class=sr-only>B</th></tr></thead><tbody>"
            )
            .unwrap();
            for row in 0..1 + self.random.below(3) {
                let label = format!("Row {row}");
                let more = self.pick(&["", "", "<p>about it</p>"]);
                let own = if more.is_empty() {
                    label.clone()
                } else {
                    format!("<div>{label}</div>")
                };
                write!(wide, "<tr><th>{own}{more}</th>").unwrap();
                for column in 0..width {
                    let cell = self.pick(&[
                        "Yes",
                        "No",
                        "10",
                        "",
                        "<svg aria-hidden=true><path/></svg>Yes",
                        "<svg aria-hidden=true><circle/><rect/></svg>Yes",
                        "<svg><path/></svg>Yes",
                        "<svg aria-hidden=true><g/></svg>No",
                    ]);
                    write!(wide, "<td>{cell}</td>").unwrap();
                    if column == plan {
                        let end = if self.chance(4) {
                            format!(" {}", PLANS[plan])
                        } else {
                            String::new()
                        };
                        write!(narrow, "<tr><th>{label}</th><td>{cell}{end}</td></tr>").unwrap();
                    }
                }
                wide.push_str("</tr>");
            }
            narrow.push_str("</tbody></table>");
        }
        self.turns("div", &format!("{wide}</table>"), &narrow)
    }

    /// The same boxes again, along the rows or down the columns.
    fn cards_twice(&mut self) -> String {
        let (width, height) = (1 + self.random.below(4), 1 + self.random.below(3));
        let mut rows: Vec<Vec<String>> = Vec::new();
        for _ in 0..height {
            let row = (0..width).map(|_| {
                let cell = self.cell();
                match self.random.below(6) {
                    0 => format!("<a href=/x>{cell}</a>"),
                    1 => format!("<strong>{cell}</strong> <span>x</span>"),
                    2 => format!("<svg width=8><path d=M0/></svg>{cell}"),
                    _ => cell.to_string(),
                }
            });
            rows.push(row.collect());
        }
        let tag = self.pick(&["p", "div", "h3", "li"]);
        let along: String = rows
            .iter()
            .flatten()
            .map(|cell| format!("<div>{cell}</div>"))
            .collect();
        let narrow = if self.chance(3) {
            rows.iter()
                .flatten()
                .map(|cell| format!("<{tag}>{cell}</{tag}>"))
                .collect()
        } else {
            let mut cards = String::new();
            for x in 0..width {
                let card: String = rows
                    .iter()
                    .map(|row| format!("<{tag}>{}</{tag}>", row[x]))
                    .collect();
                write!(cards, "<div>{card}</div>").unwrap();
            }
            if self.chance(2) {
                format!("<div>{cards}</div>")
            } else {
                cards
            }
        };
        let tag = self.pick(&["div", "div", "section", "p", "span"]);
        self.turns(tag, &along, &narrow)
    }

    /// A grid of plans, and one with a menu that shows one of them.
    fn plans_twice(&mut self) -> String {
        let width = 2 + self.random.below(3);
        let plan = self.random.below(width);
        let has_names = self.chance(2);
        let spans = self.chance(2);
        let span = if spans { " class=col-span-2" } else { "" };
        let mut wide = String::from("<div>");
        if has_names && self.chance(2) {
            wide.push_str("<div></div>");
        }
        let plans = if self.chance(8) {
            ["Free", "Pro", "Free", "Pro"]
        } else {
            ["Free", "Basic", "Pro", "Team"]
        };
        for name in &plans[..width] {
            let span = if spans && self.chance(12) {
                self.pick(&[
                    "",
                    " class=col-span-x",
                    " class='x col-span-18446744073709551615'",
                    " class=col-span-3",
                ])
            } else {
                span
            };
            let name = match self.random.below(12) {
                0 => format!("<b>{name}</b>"),
                1 => format!("<h3>{name}</h3>"),
                2 => format!("<b>{name}</b><i></i>"),
                _ => name.to_string(),
            };
            write!(wide, "<div{span}>{name}</div>").unwrap();
        }
        wide.push_str("</div>");
        let mut narrow = String::from("<label for=plan>");
        narrow.push_str(self.pick(&["Select plan", "Choose a plan", "Pick one", "select a plan"]));
        narrow.push_str(self.pick(&[
            "</label>",
            "</label>",
            "</label>",
            "</label>",
            "</label><label for=plan>x</label>",
            "</label><label for=x>x</label>",
        ]));
        narrow.push_str(self.pick(&[
            "<select id=plan>",
            "<select id=plan>",
            "<select id=plan>",
            "<select id=plan>",
            "<select id=plan multiple>",
            "<select>",
        ]));
        let marks = self.chance(2);
        for (n, name) in plans[..width].iter().enumerate() {
            let mark = if n == plan && marks {
                " selected"
            } else if n < plan && !marks {
                " disabled"
            } else {
                ""
            };
            write!(narrow, "<option{mark}>{name}</option>").unwrap();
        }
        narrow.push_str("</select>");
        let icon = if self.chance(3) {
            "<button type=button data-state=closed><svg><path d=M0/></svg></button>"
        } else {
            ""
        };
        let wrap = self.chance(3);
        if wrap {
            narrow.push_str("<div>");
        }
        let repeats = self.chance(8);
        for section in 0..1 + self.random.below(3) {
            let section = if repeats { 0 } else { section };
            write!(wide, "<div><h3>Part {section}</h3>").unwrap();
            write!(narrow, "<div><h3>Part {section}</h3>").unwrap();
            for row in 0..1 + self.random.below(4) {
                write!(wide, "<div><div>Row {row}{icon}</div>").unwrap();
                let shared = has_names && spans && self.chance(4);
                let mut value = self.cell();
                if shared {
                    write!(wide, "<div class=col-span-{}>{value}</div>", width * 2).unwrap();
                }
                for column in usize::from(!has_names)..width {
                    if shared {
                        break;
                    }
                    let cell = self.cell();
                    write!(wide, "<div>{cell}</div>").unwrap();
                    if column == plan {
                        value = cell;
                    }
                }
                wide.push_str("</div>");
                write!(
                    narrow,
                    "<div><div>Row {row}{icon}</div><div>{value}</div></div>"
                )
                .unwrap();
            }
            wide.push_str("</div>");
            narrow.push_str("</div>");
        }
        if wrap {
            narrow.push_str("</div>");
        }
        self.turns("div", &wide, &narrow)
    }

    fn twice(&mut self) -> String {
        match self.random.below(6) {
            0 | 1 => self.table_twice(),
            2 => self.sections_twice(),
            3 => self.cards_twice(),
            _ => self.plans_twice(),
        }
    }

    fn menu(&mut self) -> String {
        let count = 1 + self.random.below(7);
        let class = self.pick(&[
            "menu",
            "side-menu",
            "widget",
            "related",
            "sidebar",
            "newsletter",
            "link-farm",
            "x-related-y",
            "columns",
            "tag_cloud",
            "breadcrumbs",
            "related-work",
            "noprint",
            "pagination",
        ]);
        let attr = self.pick(&["class", "class", "id"]);
        let tag = self.pick(&[
            "div", "div", "section", "aside", "ul", "header", "center", "span", "nav",
        ]);
        let (before, after) = self.random.pick(&[
            ("<li>", "</li>"),
            ("", " | "),
            ("", " "),
            ("<div>", "</div>"),
            ("", ""),
        ]);
        let links = self.links(count, before, after);
        let list = if before == "<li>" && tag != "ul" {
            format!("<ul>{links}</ul>")
        } else {
            links
        };
        let size = self.near(&[10, 32, 64, 100, 180, 240, 256]);
        let words = self.words(size);
        let text = self.random.pick(&[0, 0, 0, 1, 2, 3]);
        let text = match text {
            1 => format!("<p>{words}</p>"),
            2 => format!("<h3>Title</h3><p>{words}</p>"),
            3 => words,
            _ => String::new(),
        };
        let role = self.pick(&[
            "",
            "",
            "",
            " role=note",
            " role=note",
            " role=doc-tip",
            " role=navigation",
            " role=main",
        ]);
        format!("<{tag} {attr}=\"{class}\"{role}>{text}{list}</{tag}>")
    }

    /// Other pages of the site.
    fn more(&mut self) -> String {
        let title = self.pick(&[
            "Related stories",
            "More from the town",
            "Most popular",
            "Trending now",
            "About rivers",
            "More from a town that has quite a long name",
            "Recommended for you",
        ]);
        let class = self.pick(&[
            "",
            "",
            "related-posts",
            "most-popular",
            "x more-stories",
            "unrelated-posts",
        ]);
        let tag = self.pick(&["div", "section", "aside", "ul", "main"]);
        let heading = self.pick(&["h2", "h3", "h4", "h5", "p", "b"]);
        let item = self.pick(&["article", "li", "div", "h3"]);
        let mut items = String::new();
        for _ in 0..self.random.below(4) {
            let size = self.near(&[10, 30, 80, 120]);
            let (name, text) = (self.name(), self.words(size));
            let inner = self.pick(&["h3", "h4", "span", "b"]);
            write!(
                items,
                "<{item}><{inner}><a href=/x>{name}</a></{inner}>{text}</{item}>"
            )
            .unwrap();
        }
        format!("<{tag} class=\"{class}\"><{heading}>{title}</{heading}>{items}</{tag}>")
    }

    /// Rows or teasers with many links.
    fn linked(&mut self) -> String {
        let mut out = String::new();
        for _ in 0..1 + self.random.below(3) {
            let count = 1 + self.random.below(5);
            let (before, after) = self.random.pick(&[
                ("<li>", "</li>"),
                ("", ", "),
                ("<div>", "</div>"),
                ("", " "),
                ("<div><b>about</b>", "</div>"),
                ("<div><div>x</div><div><a href=/y>y</a></div>", "</div>"),
                ("<h3>", "</h3>"),
                ("<p>", "</p>"),
            ]);
            let links = self.links(count, before, after);
            let links = if before == "<li>" {
                format!("<ul>{links}</ul>")
            } else {
                links
            };
            let size = self.near(&[0, 5, 40, 80]);
            let text = self.words(size);
            let tag = self.pick(&["div", "div", "section", "p"]);
            write!(out, "<{tag}>{links}{text}</{tag}>").unwrap();
        }
        out
    }

    /// Buttons that are there again and again.
    fn comments(&mut self) -> String {
        let count = self.near(&[3, 5]);
        let label = self.pick(&[
            "Reply",
            "Share",
            "Copy link",
            "a label of just 25 letter",
            "a label of all 26 letters.",
        ]);
        let href = self.pick(&[
            "#",
            "",
            " ",
            "javascript:void(0)",
            "java\nscript:x",
            "?reply=1",
            "?action=edit&id=1",
            "?action=show&id=1",
            "?replytocom=5#respond",
            "?page=2",
            "#c",
            "?do=un%6Cike",
            "?hide&id=2",
            "?op=mark",
            "?act=close",
            "?cmd=reopen",
            "?verb=comment",
            "?op=open",
            "?id=1",
            "?Action=EDIT",
        ]);
        let tag = self.pick(&[
            "a",
            "a",
            "a",
            "button",
            "button type=submit",
            "button type=button",
        ]);
        let around = self.pick(&["div", "p", "li", "span", "td", "pre"]);
        let text = self.pick(&[
            "",
            "",
            "see ",
            "(",
            "<b>so </b>",
            "<div>so</div>",
            "· ",
            "1, ",
            "<a href=/x>so</a>, ",
            "<a href=/x>so</a> ",
            "<i> </i>",
            "so<b><i><u><s><em>",
            "so<b><i><u><s><em><small>",
            "<code>",
            "x<i><!--x--></i>",
            "<b><i><u><s>.</s></u></i></b>",
        ]);
        let few = self.random.pick(&[29, 30, 31, 32, 33]);
        let text = if self.chance(10) {
            format!("so{}", "<i>.</i>".repeat(few / self.random.pick(&[1, 2])))
        } else {
            text.into()
        };
        let numbered = self.chance(2);
        (0..count)
            .map(|n| {
                let end = if href == "#c" && numbered {
                    n.to_string()
                } else {
                    String::new()
                };
                let close = tag.split(' ').next().unwrap();
                format!("<{around}>{text}<{tag} href=\"{href}{end}\">{label}</{close}></{around}>")
            })
            .collect()
    }

    fn picture(&mut self) -> String {
        let hex = |text: &str| {
            text.bytes()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let badge = hex(self.pick(&[
            "https://img.shields.io/x.svg",
            "http://a.b/badge.svg",
            "https://a.b/photo.png",
            "ftp://a.b/badge",
            "HTTPS://CODECOV.IO/x",
            "https://é/badge",
        ]));
        let source = match self.random.below(12) {
            0 => "https://avatars.githubusercontent.com/u/1".into(),
            1 => "//www.gravatar.com/avatar/x".into(),
            2 => self
                .pick(&[
                    "/a_44x44.png",
                    "https://cdn.x/a_44x44.png",
                    "https://cdn.x/a_44x44",
                ])
                .into(),
            3 => "https://cdn.x/a_48x48.png?b".into(),
            4 => {
                let (a, b) = (self.near(&[128]), self.near(&[128]));
                let first = self.pick(&[
                    "",
                    "",
                    "w_,h_1/",
                    "w_5/",
                    "w_99999999999,h_1/",
                    "w_200,h_200/",
                    "w_w_",
                ]);
                format!("https://substackcdn.com/image/fetch/{first}w_{a},h_{b},c_fill/x.png")
            }
            5 => format!("https://camo.githubusercontent.com/{badge}/{badge}"),
            6 => format!("https://pypi-camo.global.ssl.fastly.net/x/{badge}/"),
            7 => match self.random.below(8) {
                0 => format!("https://camo.x/{}", &badge[1..]),
                1 => format!("https://camo.x/{}", &badge[..self.near(&[14, 15, 16])]),
                2 => format!(
                    "https://camo.x/{badge}{}",
                    "61".repeat((4096 - badge.len()) / 2 + self.random.below(2))
                ),
                3 => format!("https://camo.x/{badge}g0"),
                4 => format!("https://camo.x/{badge}ff"),
                5 => format!("x://camo.x{}", self.pick(&["", "/61"])),
                _ => format!("https://CAMO.x/{badge}//"),
            },
            8 => "data:image/png;base64,x".into(),
            9 => "https://gravatar.com:80/x".into(),
            10 => String::new(),
            _ => "/photo.jpg".into(),
        };
        let name = self.pick(&[
            "src",
            "src",
            "src",
            "data-src",
            "data-original",
            "data-lazy-src",
        ]);
        let set = self.pick(&[
            "",
            "",
            "",
            " srcset=\"/a.png 1x, https://gravatar.com/b 2x\"",
            " srcset=\"https://gravatar.com/b 300w, /a 1x\"",
            " srcset=\"/a,/b 0w, https://gravatar.com/c, \"",
            " srcset=\"/a (1,2) 5w, https://gravatar.com/c 1e1w\"",
            " srcset=\" , data:x 9x\"",
            " srcset=\"/a infx, https://gravatar.com/c .5X\"",
            " srcset=\"https://gravatar.com/a,, /b\"",
        ]);
        let alt = self.pick(&[
            "",
            " alt",
            " alt=\" \"",
            " alt=x",
            " alt='the Avatar'",
            " alt='my avatar '",
            " alt=AVATAR",
        ]);
        let more = self.pick(&[
            "",
            "",
            "",
            " role=presentation",
            " width=1",
            " height=32",
            " width=33 height=33",
            " width=200 height=150",
            " width=199 height=150",
            " height=0.5px",
            " width=32",
            " role=img",
        ]);
        let image = format!("<img {name}=\"{source}\"{set}{alt}{more}>");
        // What becomes of a picture shows in a table that has nothing else.
        let table = format!("<table><tr><td>{image}</td></tr></table>");
        match self.random.below(6) {
            0 => format!("<figure>{image}</figure>"),
            1 => format!("<button>{image}</button>"),
            2 => format!("<figure>{table}</figure>"),
            3 => format!("<table><tr><th>A</th></tr><tr><td>{image}</td></tr></table>"),
            4 => format!(
                "<table><tr><td>{image}</td><td>x</td></tr><tr><td></td><td>y</td></tr></table>"
            ),
            _ => table,
        }
    }

    /// Something of a manual, a wiki or a forum.
    fn utility(&mut self) -> String {
        match self.random.below(17) {
            0 | 1 => {
                let class = self.pick(&["navheader", "nav_footer", "NavFooter x", "navbar"]);
                let label = |site: &mut Self| {
                    site.pick(&[
                        "Prev",
                        "« Previous",
                        "Next »",
                        "[Up]",
                        "Home",
                        "Index",
                        "Fast Forward",
                        "Chapter",
                    ])
                };
                let cells: Vec<String> = (0..1 + self.random.below(4))
                    .map(|_| {
                        let name = label(self);
                        let cell = self.pick(&["td", "td", "th"]);
                        if self.chance(4) {
                            let size = self.near(&[5, 40, 95]);
                            return format!("<{cell}>{}</{cell}>", self.words(size));
                        }
                        let href = self.pick(&["x.html", "x.html", "x.html", "x.html", " "]);
                        let more = self.pick(&["", "", "", "", "<script>x</script>", "<p>x</p>"]);
                        format!("<{cell}><a href=\"{href}\">{name}</a>{more}</{cell}>")
                    })
                    .collect();
                let rows: String = (0..self.near(&[1, 1, 4]))
                    .map(|_| format!("<tr>{}</tr>", cells.concat()))
                    .collect();
                let summary = self.pick(&[
                    "Navigation header",
                    " navigation ",
                    "navigation FOOTER",
                    "data",
                ]);
                let nodes = "<i></i>".repeat(self.random.pick(&[0, 0, 0, 0, 140, 145, 150, 155]));
                let table =
                    format!("<table summary=\"{summary}\">{rows}<tr><td>{nodes}</td></tr></table>");
                match self.random.below(4) {
                    0 => table,
                    1 => format!("<div class=\"{class}\">{table}<hr></div>"),
                    2 => {
                        let first = self.pick(&["", "<p>x</p>", "<table></table>"]);
                        let last = self.pick(&[
                            "",
                            "<p>x</p>",
                            "<table></table>",
                            "<main></main>",
                            "<script>x</script>",
                        ]);
                        format!("<div id=\"{class}\">{first}{table}{last}{nodes}</div>")
                    }
                    _ => {
                        let (a, b) = (label(self), label(self));
                        let size = self.near(&[0, 10, 150]);
                        let text = self.words(size);
                        format!("<div class=\"{class}\"><p>{text}<a href=x>{a}</a> <a href=y>{b}</a></p></div>")
                    }
                }
            }
            2 => {
                let count = self.near(&[4, 5]);
                let line = self.pick(&["|", "|", "|", "·"]);
                let links = format!("<b>{line}</b>").repeat(self.random.below(5))
                    + &(0..count)
                        .map(|n| format!("<a href=/{n}>x</a><i>{line}</i>"))
                        .collect::<String>();
                let login = self.pick(&["login", "Sign in", "Log Out", "x"]);
                let logo = self.pick(&[
                    "",
                    "",
                    "<img src=/l.png>",
                    "<div class=logo>x</div>",
                    "<a href=/><img src=/l></a>",
                    "<p>x</p>",
                    "<div role=banner>x</div>",
                    "<a href=/>x</a>",
                    "<img src=/l.png><p>x</p>",
                ]);
                let around = self.pick(&["div", "body", "center", "header", "section", "td"]);
                format!("<{around}>{logo}<table><tr><td>{links}<a href=/l>{login}</a></td></tr></table></{around}>")
            }
            3 => {
                let label = self.pick(&[
                    "skip to content",
                    "Skip to main",
                    "Skip it",
                    "Skip to a place whose name is much too long for us",
                ]);
                let more = self.pick(&[
                    "",
                    " and more",
                    "<a href=#b>Skip to b</a>",
                    "<a href=/c>x</a>",
                ]);
                let (before, after) = self.random.pick(&[
                    ("<div>", "</div>"),
                    ("<ul><li>", "</li></ul>"),
                    ("<ul><li>x</li><li>", "</li></ul>"),
                    ("<p>", "</p>"),
                    ("<header>x<h1>y</h1>", "</header>"),
                    ("<x-skip>", "</x-skip>"),
                    ("<span>", "</span>"),
                    ("<menu><li>", "</li></menu>"),
                    ("<b>", "</b>"),
                    ("<ol><li>", "</li></ol>"),
                    ("<main>", "</main>"),
                    ("", ""),
                ]);
                format!("{before}<a href=\"#a\">{label}</a>{more}{after}")
            }
            4 => {
                let id = self.pick(&["catlinks", "x"]);
                let href = self.pick(&["/wiki/Category:A", "/category", "/x"]);
                let tag = self.pick(&["div", "aside", "nav", "p"]);
                let class = self.pick(&["x", "x", "mw-normal-catlinks"]);
                let more = self.pick(&["", "", "<p>x</p>", "<table></table>"]);
                format!("<{tag} class=catlinks id={id}><b class={class}><a href=\"{href}\">Rivers</a></b>{more}</{tag}>")
            }
            5 => {
                let href = self.pick(&[
                    "/w?title=x&action=edit",
                    "/wiki/Edit",
                    "/wiki/X",
                    "?action=edit",
                ]);
                let file = self.pick(&[
                    "/20px-OOjs_UI_icon_edit-ltr.svg.png?1",
                    "/OOjs_UI_icon_edit.svg",
                    "/x.svg",
                ]);
                let alt = self.pick(&[
                    "",
                    " alt=Edit",
                    " alt='edit on Wikidata'",
                    " alt=Map",
                    " class=mw-file-element",
                ]);
                let text = self.pick(&["", " ", "x", "[±]"]);
                let image = if text == "[±]" {
                    String::new()
                } else {
                    format!("<span><img src=\"{file}\"{alt}></span>")
                };
                format!("<p>x <a href=\"{href}\">{image}{text}</a></p>")
            }
            6 => {
                let a = self.pick(&[
                    "/edit/main/a.md",
                    "https://x.y/edit/b.mdx?c",
                    "/a.md",
                    "/edit/a\t.md",
                    "/edit/a.txt",
                    "https://[/edit/a.md",
                ]);
                let b = self.pick(&[
                    "/issues/new",
                    "https://x.y/issues/new?t=1",
                    "/issues/newer",
                    "/b.md",
                ]);
                let c = self.pick(&[
                    "",
                    "<li><a href=/c.md>c</a></li>",
                    "<li><a href=/c.md>c</a></li><li><a href=/d.md>d</a></li>",
                ]);
                let tag = self.pick(&["ul", "div", "aside", "ol"]);
                format!("<{tag}><li><a href=\"{a}\">Edit</a></li><li><a href=\"{b}\">Report</a></li>{c}</{tag}>")
            }
            7 => {
                let href = self.pick(&[
                    "/wiki/Help:Notes",
                    "/wiki/Template:X",
                    "Help:X",
                    "../Help:X",
                    "https://x.y/wiki/Help:X",
                    "/w/Help:X",
                ]);
                let tag = self.pick(&["div", "span", "ul", "tr", "p"]);
                let text = self.pick(&["", "", "·", "see"]);
                format!("<table><{tag} class=noprint><td><a href=\"{href}\">help</a>{text}</{tag}></table>")
            }
            8 => {
                let class = self.pick(&["search", "searchShortcut", "search-shortcut", "x"]);
                let keys = self.pick(&[
                    "<kbd>cmd</kbd> <kbd>k</kbd>",
                    "<kbd>⌘K</kbd>",
                    "<b>ctrl</b>",
                    "<kbd>x</kbd>",
                    "<kbd>Ctrl K</kbd>",
                    "<kbd>ctrl<b>k</b></kbd>",
                    "",
                ]);
                let text = self.pick(&["Search shortcut", "search Shortcut is", "Search",
                    "Search shortcut for all of the pages that there are on this site, and also for those on the others "]);
                let tag = self.pick(&["div", "span", "label", "button", "p"]);
                format!("<{tag} class={class}>{text} {keys}</{tag}>")
            }
            9 => {
                let class = self.pick(&[
                    "star rating",
                    "article-rating",
                    "newsletter widget",
                    "newsletter_signup",
                    "social-links",
                    "share buttons",
                    "article-actions",
                    "sponsor promo",
                    "related sponsorship",
                    "related nocontent cards",
                    "ratingwidget",
                    "related nocontent",
                    "sponsor",
                    "sponsor_widget",
                    "newsletter",
                    "newsletter subscribe",
                    "social share",
                    "cta\" data-nosnippet x=\"",
                    "notice\" data-nosnippet x=\"",
                    "x\" data-nosnippet x=\"",
                    "x\" aria-label=\"star rating",
                ]);
                let count = self.random.below(4);
                let links = self.links(count, "", " ");
                let more = self.pick(&[
                    "",
                    "<input>",
                    "<button>Go</button>",
                    "<h2>x</h2><p>y</p>",
                    "<h3>x</h3>",
                    "<h1>x</h1>",
                ]);
                let size = self.near(&[10, 100, 400, 598]);
                let text = self.words(size);
                let nodes = "<i></i>".repeat(self.random.pick(&[0, 0, 0, 118, 122, 124, 126]));
                format!("<div class=\"{class}\">{text}{links}{more}{nodes}</div>")
            }
            10 => {
                let input = self.pick(&[
                    "<input type=search>",
                    "<input type=checkbox>",
                    "<select><option>x</select>",
                    "<input>",
                    "<datalist></datalist>",
                    "",
                ]);
                let more = self.pick(&[
                    "",
                    "<button>Go</button>",
                    "<label>x</label>",
                    "<h2>x</h2>",
                    "<textarea>long</textarea>",
                ]);
                let size = self.near(&[10, 79]);
                let text = self.words(size);
                let role = self.pick(&["", "", " role=search"]);
                format!("<form{role}>{text}{input}{more}</form>")
            }
            11 => {
                let more = self.pick(&["", " checked", " style='display:none'", " hidden"]);
                let popup = self.pick(&["true", "true", "menu"]);
                let tag = self.pick(&["div", "span", "section", "li", "form"]);
                let inner = self.pick(&["", "", "<h1>x</h1>", "<main>x</main>"]);
                format!("<{tag}><input type=Checkbox aria-haspopup={popup}{more}><p>Languages</p>{inner}</{tag}>")
            }
            12 => {
                let attr = self.pick(&[
                    "data-ad-slot",
                    "data-google-query-id=x",
                    "aria-label=Advertisement",
                    "data-ad",
                ]);
                let size = self.near(&[5, 50, 60]);
                let text = self.words(size);
                let tag = self.pick(&["div", "p", "article", "img", "span"]);
                format!("<{tag} {attr}>{text}</{tag}>")
            }
            13 => {
                let href = self.pick(&["#a", " #a", "/x#a"]);
                let sign = self.pick(&[
                    "#",
                    "¶",
                    "🔗",
                    "§",
                    "",
                    "\u{200b}",
                    "\u{feff}# ",
                    "x",
                    "\u{2060}",
                    "\u{200d}#",
                    "##",
                ]);
                let class = self.pick(&["", " class=headerlink", " class=x", " class=pilcrow"]);
                let tag = self.pick(&["h2", "h3", "p", "h2><span"]);
                format!("<{tag}>Part<a href=\"{href}\"{class}>{sign}</a></{tag}>")
            }
            14 => {
                let names = self.pick(&[
                    "Copy page",
                    "Copy",
                    "Copy as Markdown",
                    "copy code",
                    "Copy it",
                    "Copy link",
                ]);
                let more = self.pick(&[
                    "",
                    "<span class=x>Copy</span>",
                    "<svg><text>x</text></svg>",
                    "<a>x</a>",
                    "<b>copy URL</b>",
                ]);
                let attr = self.pick(&[
                    "",
                    "",
                    " type=submit",
                    " type=button",
                    " aria-expanded=false",
                    " role=tab",
                ]);
                let tag = self.pick(&["div", "form", "p"]);
                format!("<{tag}>x <button{attr}><span>{names}</span> {more}</button></{tag}>")
            }
            15 => {
                let hidden =
                    self.pick(&["|", "[-]", " · ", "x", "[+]", "/", "", "•", "- | -", "–"]);
                let link = self.pick(&[
                    "",
                    "<a href=/x>[-]</a>",
                    "<a href=/x></a>",
                    "<a href=/x>x</a>",
                    "<b>[–]</b>",
                    "<p>|</p>",
                ]);
                let tag = self.pick(&["span", "div", "p"]);
                format!("<{tag}><i aria-hidden=true>x</i>{hidden}{link}</{tag}>")
            }
            _ => {
                let class = self.pick(&["actions", "subline", "votelinks", "x"]);
                let act = self.pick(&[
                    "vote?id=1&how=up",
                    "/hide?id=2",
                    "/Hide?id=2",
                    "unfavorite?x",
                    "reply?id=3",
                    "item?id=4",
                    "flag",
                ]);
                let label = self.pick(&["hide", "[flag]", "Reply", "a thing", ""]);
                let line = self.pick(&[" | ", " | ", "|", "<b>|</b>", "<b>x</b>|<b>x</b>", " · "]);
                let (first, last) = (self.pick(&["", "", "|"]), self.pick(&["", "", " | "]));
                let around = self.pick(&["span", "font", "div", "p", "small"]);
                let body = self.words(30);
                let inner = self.pick(&[
                    "",
                    "<table><tr><td>x</td></tr></table>",
                    "<pre>x</pre>",
                    "<img src=/x>",
                ]);
                let end = self.pick(&[
                    "",
                    "<td class=ind indent=1></td>",
                    "<td>y</td>",
                    "<td class=actions></td>",
                ]);
                format!(
                    "<table><tr><td class=default><{around} class={class}>{first}<a href=\"{act}\">{label}</a>{line}<a href=\"{act}\">{label}</a>{last}</{around}>\
                     {body}{inner}</td>{end}</tr></table>"
                )
            }
        }
    }

    fn code(&mut self) -> String {
        let label = self.pick(&[
            "Copy",
            "Run this code",
            "Copy all of this code to the clip board",
            "",
        ]);
        let bar = self.pick(&["div", "span", "p", "header", "label", "figure"]);
        let more = self.pick(&[
            "",
            "bash",
            "a name that is longer than any language",
            "<a href=/raw>raw</a>",
            "<a href=#x>x</a>",
        ]);
        let tag = self.pick(&["button", "button", "a role=button", "span"]);
        let toolbar = format!("<{bar}>{more}<{tag}>{label}</{tag}></{bar}>");
        let button = format!("<{tag}>{label}</{tag}>");
        let first = if self.chance(2) { toolbar } else { button };
        let last = if self.chance(4) {
            first.clone()
        } else {
            String::new()
        };
        let around = self.pick(&["div", "figure", "section", "td", "div role=region"]);
        let between = self.pick(&["", " ", "<!--x-->", "x"]);
        format!("<{around}>{first}{between}<pre>let x = 1;</pre>{last}</{around}>")
    }

    fn header(&mut self) -> String {
        let title = self.pick(&["", "<h1>The title</h1>", "<div><h1>The title</h1></div>"]);
        let count = self.random.below(5);
        let links = self.links(count, "", " ");
        let more = self.pick(&[
            "",
            "<nav>x</nav>",
            "<p>by me</p>",
            "<form role=search>x</form>",
            "<form>x</form>",
        ]);
        let size = self.near(&[5, 60, 118]);
        let text = self.words(size);
        format!("<header>{title}{links}{more}{text}</header>")
    }

    fn part(&mut self) -> String {
        let part = match self.random.below(16) {
            0..=3 => self.paragraphs(),
            4 | 5 => self.menu(),
            6 => self.more(),
            7 => self.linked(),
            8 => self.comments(),
            9 => self.picture(),
            10 | 11 => self.utility(),
            12 => self.code(),
            13 => self.header(),
            14 => self.twice(),
            _ => {
                let (class, tag) = (
                    self.pick(&["", " id=content", " id=main", " class=x"]),
                    self.pick(&["div", "section", "aside"]),
                );
                let inner: String = (0..1 + self.random.below(3)).map(|_| self.part()).collect();
                return format!("<{tag}{class}>{inner}</{tag}>");
            }
        };
        self.spoil(part)
    }

    fn page(&mut self) -> String {
        if self.chance(4) {
            let both = self.twice();
            return if self.chance(2) {
                format!("<main>{both}</main>")
            } else {
                both
            };
        }
        let mut out = String::new();
        if self.chance(3) {
            out += &self.header();
        }
        for _ in 0..1 + self.random.below(3) {
            let tag = self.pick(&[
                "main",
                "article",
                "article",
                "div",
                "div",
                "section",
                "div role=main",
                "",
            ]);
            let inner: String = (0..1 + self.random.below(5)).map(|_| self.part()).collect();
            let name = tag.split(' ').next().unwrap();
            if name.is_empty() {
                out += &inner;
            } else {
                write!(out, "<{tag}>{inner}</{name}>").unwrap();
            }
        }
        if self.chance(6) {
            out = format!("<style>.x{{display:none}}@media (min-width:600px){{.menu{{display:none}}}}</style>{out}");
        }
        out
    }
}

/// The same seed always gives the same ones.
pub fn sites(seed: u64, count: usize) -> Vec<String> {
    let mut random = Random(seed);
    let mut page = || {
        Site {
            random: &mut random,
        }
        .page()
    };
    (0..count).map(|_| page()).collect()
}

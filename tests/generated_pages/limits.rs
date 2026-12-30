//! Pages that go past each size and each count that pleb's rules have, one step at a time.

/// What comes before, what is repeated, what comes after, and how often at most.
///
/// `{100}` stands for so many letters. With several numbers, there is a page for each.
type Sweep = (&'static str, &'static str, &'static str, usize);

const LINKS: &str = "<a href=/1>bbb</a> <a href=/2>bbb</a> <a href=/3>bbb</a>";

const SWEEPS: &[Sweep] = &[
    // Which element has the article.
    ("<article>", "a", "</article><p>{0,99,100,299,300,301,303,500,1200}</p>", 420),
    ("<p>x</p><main>", "a", "</main><p>{0,99,100,299,300,301,303,500,1200}</p>", 420),
    ("<p>x</p><main><h1>t</h1>", "a", "</main><p>{100,300,500,1200}</p>", 420),
    ("<article>", "a", "</article>x<article>{99,100,130,186,250}</article>", 480),
    ("<article>{186}</article>x<article>", "a", "</article>x<article>{0,50,100,101}</article>", 480),
    ("<p>x</p><div>", "a", "</div><p>{0,149,150,151,300,301}</p>", 320),
    ("<p>x</p><section>", "a", "</section><section>{149,150,200}</section>", 320),
    ("<p>x</p><div><p>", "a", "</p></div><div><p>{0,10,200}</p></div>", 210),
    ("<p>x</p><div><p>", "a", "</p></div><div><h2>b</h2>{50,200}</div>", 420),
    ("<p>x{200}</p><div>", "a", "</div><div>{100,150,180}<table><tr><td>{200}</table></div>", 420),
    ("<p>x</p><div>{160}<a href=/x>", "a", "</a></div><div>{170}</div>", 200),
    // And how far in it is.
    ("<main><p>x</p><div>", "a", "</div><p>{0,30,31,32,33,150,170}</p></main>", 820),
    ("<main><p>x</p><div>", "a", "</div><div>{100,149,150,151,160,200}</div></main>", 820),
    ("<main><div>{700}</div>", "a", "</main>", 60),
    ("<main><div>{700}</div><div><p>", "a", "</p></div></main>", 60),
    ("<main><div>{700}</div><section><h2>r</h2><ul>", "<li><div><a href=/x>b</a><b>c</b></div></li>", "</ul></section></main>", 6),
    // What is left of it after the menus went.
    ("<article>", "a", "<nav>{100,300,400,900}</nav></article><p>{120,300,500}</p>", 420),
    ("<article>", "a", "<nav>{300}</nav></article><p>{120,201}</p><p>{200}</p>", 260),
    // Menus.
    ("<p>x{300}</p><aside>", "a", "</aside>", 260),
    ("<p>x{300}</p><aside>{200}", "<a href=/x>bbbbbbbbbbbb</a> ", "</aside>", 60),
    ("<p>x{300}</p><aside>{0,190,200}<a href=/x>", "a", "</a><a href=/1>b</a><a href=/2>b</a><a href=/3>b</a><a href=/4>b</a></aside>", 420),
    ("<main>x{300}<aside role=note><a href=/x>{100}</a>", "a", "</aside></main>", 220),
    ("<main>x{300}<aside role=note><a href=/x>{60}</a><a href=/x>{60}</a>", "a", "</aside></main>", 260),
    ("<p>x{300}</p><div><a href=/1>", "a", "</a><a href=/2>{32}</a><a href=/3>{32}</a></div>", 40),
    ("<p>x{300}</p><div><a href=/1>{20}</a><a href=/2>{20}</a><a href=/3>{20}</a>", "a", "</div>", 40),
    ("<p>x{300}</p><div>", "<a href=/1>bbbb</a> ", "</div>", 7),
    ("<header><h1>t</h1><div>", "<a href=/1>bbbb</a> ", "</div></header><main>{300}</main>", 7),
    ("<p>x{300}</p><div><div>", "a", "</div><div><a href=/1>{20}</a><a href=/2>{20}</a><a href=/3>{20}</a></div></div>", 40),
    ("<p>x{300}</p><div>", "a", "<div><a href=/1>{30}</a><a href=/2>{30}</a><a href=/3>{30}</a></div></div>", 40),
    ("<div id=side-menu><a href=/1>bbb</a></div><p>", "a", "</p>", 262),
    ("<div id=side-menu><a href=/1>bbb</a></div><aside>{0,20}</aside><p>", "a", "</p>", 262),
    ("<p>x{300}</p><div class=related><a href=/1>{80,100}</a><a href=/2>{80}</a>", "a", "</div>", 262),
    ("<p>x{300}</p><div class=related><a href=/1>", "a", "</a><a href=/2>b</a>{100}</div>", 100),
    ("<p>x{300}</p><div class=related>{250}<a href=/1>", "a", "</a><a href=/2>b</a><a href=/3>b</a><a href=/4>b</a><a href=/5>b</a></div>", 500),
    ("<p>x{300}</p><div class=related>{0,10,300}", "<a href=/1>bbbb</a> ", "</div>", 8),
    ("<p>x{300}</p><div class='newsletter x'>", "a", "</div>", 110),
    ("<p>x{300}</p><div class='newsletter x'><a href=/1>b</a>", "a", "</div>", 250),
    ("<p>x{300}</p><center>", "<a href=/1>bbbb</a> ", "</center>", 8),
    ("<p>x{300}</p><center><a href=/1>", "a", "</a><a href=/2>{20}</a><a href=/3>{20}</a><a href=/4>{20}</a><a href=/5>{20}</a></center>", 30),
    ("<p>x{300}</p><center><a href=/1>{8}</a><a href=/2>{8}</a><a href=/3>{8}</a><a href=/4>{8}</a><a href=/5>{8}</a>", "a", "</center>", 20),
    // Other pages.
    ("<main>{300}<div><h2>Related stories</h2>", "a", "</div></main>", 90),
    ("<main>{300}<div><h2>Related stories</h2><a href=/1>", "a", "</a>{100}</div></main>", 100),
    ("<main>{300}<div><h2>more from ", "a", "</h2><a href=/x>b</a></div></main>", 45),
    ("<main>{300}<div><h2>Related stories</h2>{200}", "<article>b</article>", "</div></main>", 4),
    ("<main>{300}<div><h2>Related stories</h2>{200}", "<h3><a href=/x>b</a></h3>", "</div></main>", 4),
    ("<main>{300}<div><h2>Related stories</h2>{200}<div>", "<h4><a href=/x>b</a></h4>", "</div></div></main>", 4),
    ("<main><div><p>", "a", "</p><section><a href=/1>b</a><a href=/2>b</a></section></div></main>", 310),
    ("<main><div><p>{300,320}</p><section>{70}<a href=/1>", "a", "</a><a href=/2>b</a></section></div></main>", 180),
    ("<main><div><p>{400}</p><section>{20}", "<a href=/1>{12}</a>", "</section></div></main>", 5),
    ("<main><div><p>{400}</p><section><a href=/1>{20}</a><a href=/2>{20}</a>", ",", "</section></div></main>", 14),
    ("<main><div><p>{400}</p><section><a href=/1>{20}</a><a href=/2>{20}</a>", "，", "、</section></div></main>", 14),
    ("<main><div><p>{400}</p><section><a href=/1>{20}</a><a href=/2>{20}</a><ul>", "a", "</ul></section></div></main>", 60),
    ("<main><div><p>{400}</p><section>", "<div><i>b</i><b><a href=/1>b</a></b><b><a href=/2>b</a></b></div>", "</section></div></main>", 5),
    ("<main><div><p>{400}</p><section>b<div>", "<b><a href=/1>b</a></b>", "<i>b</i></div><div><i>b</i><b><a href=/1>b</a></b><b><a href=/2>b</a></b></div></section></div></main>", 4),
    // Boxes that serve a site.
    ("<header><h1>t</h1><a href=/1>b</a><a href=/2>b</a><a href=/3>b</a>", "a", "</header><main><h1>t</h1>x</main>", 125),
    ("<header><h1>t</h1>", "<a href=/1>b</a>", "</header><main><h1>t</h1>x</main>", 5),
    ("<main>x<form><input type=search>", "a", "</form></main>", 85),
    ("x<form>", "a", "</form>", 85),
    ("<table><tr><td><a href=/1>", "a", "</a><b>|</b><a href=/2>a</a><b>|</b><a href=/3>a</a><b>|</b><a href=/4>a</a><b>|</b><a href=/5>login</a></td></tr></table>x", 45),
    ("<table><tr><td>", "<a href=/1>a</a>", "<b>|</b><b>|</b><b>|</b><a href=/5>login</a></td></tr></table>x", 7),
    ("<table><tr><td>", "<b>|</b>", "<a href=/1>a</a><a href=/2>a</a><a href=/3>a</a><a href=/4>a</a><a href=/5>login</a></td></tr></table>x", 5),
    ("<table>", "<tr><td><b>|</b><a href=/1>a</a><a href=/2>a</a><a href=/4>a</a><b>|</b><b>|</b><a href=/5>login</a><a href=/3>a</a></td></tr>", "</table>x", 3),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td><td>", "a", "</td></tr></table>x", 100),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td><td>{90}</td><td>{90}</td><td>{90}</td><td>{80}</td><td>", "a", "</td></tr></table>x", 60),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td>", "<td>a</td>", "</tr></table>x", 13),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td></tr>", "<tr><td>a</td></tr>", "</table>x", 6),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td>", "<th>a</th>", "</tr></table>x", 3),
    ("<table summary=navigation><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td><td>", "<i></i>", "</td></tr></table>x", 160),
    ("<div class=navheader><a href=/1>prev</a><a href=/2>next</a>", "<i></i>", "</div>x", 165),
    ("<div class=navheader><a href=/1>prev</a><a href=/2>next</a>", "a", "</div>x", 165),
    ("<div class=navheader><table><tr><td><a href=/1>prev</a></td><td><a href=/2>next</a></td></tr></table>", "a", "</div>x", 45),
    ("<div class='newsletter widget'><input>", "a", "</div>x", 610),
    ("<div class='newsletter widget'><input>", "<i></i>", "</div>x", 135),
    ("<div class='share buttons'>", "<a href=/x>b</a>", "</div>x", 4),
    ("<div class=search>search shortcut ", "a", " <kbd>cmd</kbd></div>x", 90),
    ("<p>a<div data-ad-slot>", "a", "</div>", 65),
    ("<p>a<a href=#b>skip to ", "a", "</a>b", 50),
    ("<p>x<button>copy page ", "<b>copy</b>", "</button>", 6),
    ("<p>x<button><b>copy page</b><b>", "a", "</b></button>", 70),
    ("<table><tr><td class=ind indent=1></td><td class=default>a</td></tr>", "<tr><td></td></tr>", "</table>", 3),
    ("<table><tr><td>a</td><td><pre>b</pre><span class=actions><a href='hide?1'>hide</a></span></td></tr>", "<tr><td>a</td><td>b</td></tr>", "</table>", 3),
    // Buttons that are there again and again.
    ("<div>", "<button>Reply</button> ", "</div>x", 5),
    ("<div>", "<a href=#>Reply</a> ", "</div>x", 7),
    ("<div>", "<a href='?reply=1'>Reply</a> ", "</div>x", 7),
    ("<div>", "<p><a href=#a>Reply</a></p>", "<a href=#b>Reply</a></div>x", 7),
    ("", "<p>one two three <a href=#a>Reply</a><p>one two three <a href=#>Reply</a>", "", 4),
    ("<p>one two three <a href=#>Reply</a>", "<p>one two three <a href=#a>Reply</a>", "<p>one two three <a href=?reply>Reply</a>", 5),
    ("<div><button>", "a", "</button><button>{25,26}</button><button>{25,26}</button><button>{25,26}</button></div>x", 27),
    ("<p>so", "<i>.</i>", "<a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a>", 35),
    ("<p>so<i>", "<!---->", "</i><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a>", 35),
    ("<p>so", "<b>", "<a href=#c>a</a><p></b></b></b></b></b></b></b></b><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a><p><a href=#c>a</a>", 8),
    ("<p><a href=#c>a", "<i></i>", "<code>b</code></a><p><a href=#c>ab</a><p><a href=#c>ab</a><p><a href=#c>ab</a><p><a href=#c>ab</a><p><a href=#c>ab</a>", 20),
    // Numbers that are there twice, and cells with nothing else.
    ("<p><span class=sr-only>", "5", "</span><span aria-hidden=true>5</span>", 3),
    ("<p><span class=sr-only>5</span><span aria-hidden=true>5", "<i></i>", "</span>", 130),
    ("<p><span class=sr-only>5</span><span aria-hidden=true>5", " ", "</span>", 70),
    ("<table><tr><td>a</td><td><span class=sr-only>", "b", "</span></td></tr></table>", 70),
    // Code.
    ("<div><button>", "a", "</button><pre>b</pre></div>", 36),
    ("<div><p>", "a", "<button>b</button></p><pre>b</pre></div>", 36),
    ("<pre><div>", "a", "<button>b</button></div>b</pre>", 36),
    // Pictures.
    ("<table><tr><td><img src=/x alt=a width=", "1", "></td></tr></table>", 3),
    ("<table><tr><td><img src='https://camo.x/687474703a2f2f782f6261646765", "61", "'></td></tr></table>", 2040),
    ("<table><tr><td><img src='https://gravatar.com/", "a", "'></td></tr></table>", 2),
];

/// Numbers that are written out, from the first to the last.
const NUMBERS: &[(&str, usize, usize)] = &[
    ("<table><tr><td><img src=/x alt width=#></td></tr></table>", 0, 40),
    ("<table><tr><td><img src=/x alt=a height=#></td></tr></table>", 0, 3),
    ("<table><tr><td><img src=https://gravatar.com/x width=# height=150></td></tr></table>", 190, 210),
    ("<table><tr><td><img src=https://gravatar.com/x width=200 height=#></td></tr></table>", 140, 160),
    ("<table><tr><td><img src='https://substackcdn.com/image/fetch/w_#,h_#/x'></td></tr></table>", 0, 140),
    ("<table><tr><td><img src='https://substackcdn.com/image/fetch/w_#,h_64/x'></td></tr></table>", 60, 70),
    ("<table><tr><td><img srcset='https://gravatar.com/x 1x, /a #w'></td></tr></table>", 990, 1010),
    ("<table><tr><td><img srcset='https://gravatar.com/x #w, /a 2x'></td></tr></table>", 1990, 2010),
    ("<style>.a{color:rgba(255,255,255,.#);background:#ffffff}</style><p class=a>x<p style='color:rgba(255,255,255,.0#)'>y", 100, 999),
    ("<p style='color:rgb(#,255,255);background:white'>x<p style='color:rgb(9,#,9);background:rgb(9,9,9)'>y", 0, 255),
    ("<p style='text-indent:-#px'>x<p style='position:fixed;left:-#px'>y<p style='text-indent:-#em'>z", 0, 1100),
];

/// `{1,2}` as so many letters each.
fn spelled(text: &str) -> Vec<String> {
    let Some((before, rest)) = text.split_once('{') else {
        return vec![text.to_owned()];
    };
    let (sizes, after) = rest.split_once('}').unwrap();
    let mut all = Vec::new();
    for size in sizes.split(',') {
        for end in spelled(after) {
            all.push(format!(
                "{before}{}{end}",
                "b".repeat(size.parse().unwrap())
            ));
        }
    }
    all
}

pub fn limits() -> Vec<String> {
    let mut cases = Vec::new();
    for (before, piece, after, most) in SWEEPS {
        let piece = &spelled(piece)[0];
        // Of the longest one, only the end matters.
        let first = if *most > 1000 { most - 30 } else { 0 };
        for before in spelled(before) {
            for after in spelled(after) {
                for count in first..=*most {
                    let middle = piece.repeat(count);
                    cases.push(format!("{before}{middle}{after}"));
                    // Some limits are for bytes and some for characters.
                    if *piece == "a" && count <= 140 {
                        cases.push(format!("{before}{}{after}", "é".repeat(count)));
                        cases.push(format!("{before}{}{after}", "a ".repeat(count)));
                    }
                }
            }
        }
    }
    for (page, first, last) in NUMBERS {
        cases.extend((*first..=*last).map(|number| {
            let page = page.replace("#ffffff", "\0");
            page.replace('#', &number.to_string())
                .replace('\0', "#ffffff")
        }));
    }
    const SIZES: &[&str] = &[
        "", "0w", "1w", "2w", "1x", ".001x", ".002X", "infx", "-5w", "nanw", "1e1w", "+2w", "5h",
        "w", "x", "2x 3w", "1w,", "(,) 5w", "2 w", "1.5w", "999w", "1000w", "1001w",
    ];
    for a in SIZES {
        for b in SIZES {
            for (first, second) in [
                ("https://gravatar.com/x", "/a"),
                ("data:x", "https://gravatar.com/x"),
                ("/a,", "https://gravatar.com/x"),
            ] {
                cases.push(format!(
                    "<table><tr><td><img srcset='{first} {a}, {second} {b}'></td></tr></table>"
                ));
                cases.push(format!("<table><tr><td><img srcset='{first} {a},{second} {b},' src=/x></td></tr></table>"));
            }
        }
    }
    for count in 0..=6 {
        for size in 0..=40 {
            let name = "a".repeat(size);
            let links = format!("<a href=/x>{name}</a> ").repeat(count);
            for around in [
                "div",
                "center",
                "aside",
                "section class=related",
                "ul class=sidebar",
                "div id=side-menu",
            ] {
                let end = around.split(' ').next().unwrap();
                cases.push(format!(
                    "<p>x{}</p><{around}>{LINKS}{links}</{end}>",
                    "b".repeat(300)
                ));
            }
        }
    }
    cases
}

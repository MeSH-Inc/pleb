use super::*;

const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R >>";
const PAGES_1: &str = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
const HELV: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

fn build_pdf(objects: &[String]) -> ReadOnlyPdf {
    ReadOnlyPdf::from_bytes(assemble_pdf(objects, None)).unwrap()
}

fn page_obj(resources: &str, contents: usize) -> String {
    format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources {resources} /Contents {contents} 0 R >>")
}

fn single_pdf(fonts: &str, stream: &str, extra: Vec<String>) -> ReadOnlyPdf {
    let mut objects = vec![
        CATALOG.into(),
        PAGES_1.into(),
        page_obj(&format!("<< /Font << {fonts} >> >>"), 4),
        stream_object(stream),
    ];
    objects.extend(extra);
    build_pdf(&objects)
}

fn ptext(stream: &str, md: bool) -> String {
    paper(stream, None).extract_page(0, md).unwrap().0
}

#[test]
fn document_words_and_bound_fragments_respect_compounds() {
    let lines = "iter-\nator clus-\nter How-\never work-\nloads repli-\ncating poli-\ncies sig-\nnificantly autho-\nrization iden-\ntifies recov-\nery specif-\nically re-\nduce\nread-\nonly two-\nphase lock-\nfree in-\nmemory web-\nbased on-\ndemand per-\nrequest re-\nexecuted user-\ndefined UTF-\n8 x86-\n64 re-\nsign re-\ncreation non-\ntrivial real-\ntime 123 -\n4\n```\niter-\nator\n```";
    let pdf = margin_paper(2, |i| {
        let body = if i == 1 {
            lines
        } else {
            "Iterator Cluster However Workloads Readonly Resign Recreation Reexecuted Userdefined Inmemory Webbased Ondemand Perrequest"
        };
        format!(
            "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
            body.replace('\n', ") Tj 0 -12 Td (")
        )
    });
    let text = pdf.extract_page(0, true).unwrap().0;
    assert_eq!(text,"iterator cluster However workloads replicating policies significantly authorization identifies recovery specifically reduce\nread-only two-phase lock-free in-memory web-based on-demand per-request re-executed user-defined UTF-8 x86-64 re-sign re-creation non-trivial real-time 123 - 4\n```\niter-\nator\n```");
}

#[test]
fn unicode_word_evidence_matches_case_expansions() {
    assert_eq!(fold_word("Straße"), fold_word("STRASSE"));
    assert_eq!(fold_word("Κόσμος"), fold_word("ΚΌΣΜΟΣ"));
}

#[test]
fn running_headers_and_closed_forms_cannot_override_compounds() {
    for closed in ["", "Coop Recreate Firstclass Costeffective"] {
        let pdf = margin_paper(3, |i| {
            let body = if i == 1 {
                "Our co-\nop delivers re-\ncreate first-\nclass cost-\neffective"
            } else {
                closed
            };
            format!("BT /F1 9 Tf 60 755 Td (Coop) Tj ET\nBT /F1 10 Tf 60 600 Td (Body text here.) Tj 0 -12 Td ({}) Tj ET\n",body.replace('\n',") Tj 0 -12 Td ("))
        });
        let md = pdf.extract_page(0, true).unwrap().0;
        assert!(
            md.contains("Our co-op delivers re-create first-class cost-effective"),
            "{md}"
        );
        assert_eq!(
            pdf.analysis.get().unwrap().words.contains("coop"),
            !closed.is_empty()
        );
    }
}

#[test]
fn independent_edges_never_supply_a_fragment() {
    for (left, right, x) in [
        (
            "Figure 2. Sample results are reported in-",
            "coming trends for this fiscal year show",
            60,
        ),
        (
            "Table 2. Sample results are reported in-",
            "vestigate more prose in the same paragraph.",
            60,
        ),
        (
            "1 Sample results are reported further in-",
            "vestigate more prose in the same paragraph.",
            60,
        ),
        (
            "Totals | results | 125 | 342 | sample in-",
            "vestigate more prose in the same paragraph.",
            60,
        ),
        (
            "This line of prose contains some text in-",
            "coming trends for this fiscal year show",
            60,
        ),
        (
            "This line of prose contains some text in-",
            "vestigate more prose in the same paragraph.",
            110,
        ),
    ] {
        let pdf = margin_paper(3, |i| {
            match i {
            1=>format!("BT /F1 10 Tf {x} 90 Td (This line of prose contains some text here) Tj 0 -12 Td ({left}) Tj ET\n"),
            2=>format!("BT /F1 10 Tf 60 700 Td ({right}) Tj 0 -12 Td (and continue with additional paragraphs.) Tj ET\n"),
            _=>"BT /F1 10 Tf 60 500 Td (Incoming) Tj ET\n".into(),
        }
        });
        assert!(
            pdf.extract_page(0, true).unwrap().0.ends_with(left),
            "{left}"
        );
        assert!(
            pdf.extract_page(1, true).unwrap().0.starts_with(right),
            "{right}"
        );
    }
}

#[test]
fn page_wrap_requires_aligned_prose_at_both_edges() {
    for (left, right, join) in [
        ("in", "vestigate", true),
        ("ap", "plication", true),
        ("as", "signs", true),
        ("in", "memory", false),
        ("Fig", "Figure", false),
    ] {
        for (x, y) in [(60, 700), (90, 700), (60, 420)] {
            let pdf = margin_paper(2, |i| {
                if i == 1 {
                    format!("BT /F1 10 Tf 60 90 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text {left}-) Tj ET\n")
                } else {
                    format!("BT /F1 10 Tf {x} {y} Td ({right} more prose in the same paragraph.) Tj {} -12 Td (and continue with additional paragraphs.) Tj ET\n",60-x)
                }
            });
            let a = pdf.extract_page(0, true).unwrap().0;
            let b = pdf.extract_page(1, true).unwrap().0;
            if join && x == 60 && y == 700 {
                assert!(
                    a.ends_with(&format!("{left}{right}")) && b.starts_with("more prose"),
                    "{a} / {b}"
                );
            } else {
                assert!(a.ends_with('-') && b.starts_with(right), "{a} / {b}");
            }
        }
    }
}

#[test]
fn page_wrap_leaves_the_following_indented_paragraph_separate() {
    let pdf = margin_paper(2, |i| {
        if i == 1 {
            "BT /F1 10 Tf 60 90 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text iden-) Tj ET\n".into()
        } else {
            "BT /F1 10 Tf 60 700 Td (tifying the item.) Tj 10 -16 Td (The next paragraph begins separately now.) Tj -10 -12 Td (This line of prose contains some text here) Tj ET\n".into()
        }
    });
    let a = pdf.extract_page(0, true).unwrap().0;
    let b = pdf.extract_page(1, true).unwrap().0;
    assert!(
        a.ends_with("identifying") && b.starts_with("the item.\n\nThe next paragraph"),
        "{a} / {b}"
    );
}

#[test]
fn page_wrap_never_crosses_a_code_fence_or_blank_page() {
    for fenced in [false, true] {
        let count = if fenced { 2 } else { 3 };
        let pdf = margin_paper(count, |i| {
            match i {
            1 => format!("BT /F1 10 Tf 60 102 Td ({}) Tj 0 -12 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text in-) Tj ET\n", if fenced {"```"}else{"Intro"}),
            n if n==count => "BT /F1 10 Tf 60 700 Td (vestigate more prose in the same paragraph.) Tj 0 -12 Td (and continue with additional paragraphs.) Tj ET\n".into(),
            _ => String::new(),
        }
        });
        let first = pdf.extract_page(0, true).unwrap().0;
        let second = pdf.extract_page(count - 1, true).unwrap().0;
        assert!(first.ends_with(if fenced { "in-\n```" } else { "in-" }));
        assert!(second.starts_with(if fenced {
            "```\nvestigate"
        } else {
            "vestigate"
        }));
    }
}

#[test]
fn e2_pdf_fences() {
    let stream="BT /F1 10 Tf 60 700 Td (```sh) Tj 0 -14 Td (## comment) Tj 0 -14 Td (```) Tj 0 -14 Td (# outside) Tj ET\n";
    let text = ptext(stream, true);
    assert!(
        text.contains("\n## comment") && text.contains("\\# outside"),
        "{text}"
    );
}

#[test]
fn e2_math_encoding() {
    let stream = "BT /M 10 Tf 60 700 Td (a;b:c) Tj /S 10 Tf <28292A2B2C2D2E2F5B5C5D5E5F> Tj ET\n";
    let pdf = single_pdf("/M 5 0 R /S 6 0 R", stream, vec![
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI10 /Encoding << /BaseEncoding /WinAnsiEncoding /Differences [99 /a] >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI10 >>".into(),
    ]);
    assert_eq!(pdf.extract_page(0, false).unwrap().0, "a;b:a↼↽⇀⇁↩↪▷◁♭♮♯⌣⌢");
}

#[test]
fn type1_text_ligatures_respect_font_encodings() {
    let stream = concat!(
        "BT /T 10 Tf 60 700 Td (Simpli\\002ed \\003ow ) Tj /R 10 Tf <0B0C0D0E0F> Tj ",
        "/W 10 Tf ( a\\002b) Tj /D 10 Tf ( a\\002b ) Tj <000104> Tj /U 10 Tf ( a\\002b) Tj ",
        "/S 10 Tf ( a\\002b) Tj ET\n"
    );
    let cmap="begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfchar\n<02> <005A>\nendbfchar\nendcmap\n";
    let pdf = single_pdf("/T 5 0 R /R 6 0 R /W 7 0 R /D 8 0 R /U 9 0 R /S 11 0 R", stream, vec![
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Times-Roman~18 >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMR10 >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding << /BaseEncoding /WinAnsiEncoding >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding << /Differences [0 /ff /ffi /period 4 /ffl] >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /ToUnicode 10 0 R >>".into(),
        stream_object(cmap),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol >>".into(),
    ]);
    assert_eq!(
        pdf.extract_page(0, false).unwrap().0,
        "Simplified flow fffiflffiffl ab a.b ffffiffl aZb ab"
    );
}

#[test]
fn f2_list_indent_is_not_a_third_table_column() {
    let mut stream = String::new();
    for i in 0..6 {
        let y = 700 - 12 * i;
        stream+=&format!("BT /F1 10 Tf 60 {y} Td ({i}.) Tj 22 0 Td (Left {i} numbered prose) Tj 238 0 Td (Right {i} ordinary prose) Tj ET\n");
    }
    let text = ptext(&stream, true);
    assert!(
        text.find("Left 5").unwrap() < text.find("Right 0").unwrap(),
        "{text}"
    );
}

#[test]
fn f2_partial_row_matches_are_not_a_table() {
    let mut spans = Vec::new();
    for i in 0..6 {
        for x in [60., 200., 360., 480.].into_iter().take(3 + i % 2) {
            spans.push(Span {
                x0: x,
                x1: x + 40.,
                y: 700. - 12. * i as f32,
                font_size: 10.,
                is_bold: false,
                text: "value".into(),
            });
        }
    }
    assert!(!full_width_table(&spans, 10., 612.));
}

#[test]
fn f2_fraction_and_underline_are_not_accents() {
    for (top, y, bottom) in [("x", 705, "y"), ("n", 709, "d")] {
        let stream=format!("BT /F1 10 Tf 60 {y} Td ({top}) Tj ET 60 704 m 65.2 704 l S BT /F1 10 Tf 60 697 Td ({bottom}) Tj ET\n");
        let text = ptext(&stream, false);
        assert!(
            text.contains(top) && text.contains(bottom) && !text.contains('\u{304}'),
            "{text}"
        );
    }
}

#[test]
fn wrapped_prose_guards_compounds_acronyms_and_code() {
    let lines = concat!(
        "Many ter-\nabytes with exter-\nnal access. Paral-\nlel fail-\nures in read-\n",
        "only two-\nphase client-\nserver lock-\nfree UTF-\n8 x86-\n64 API-\nble.\n",
        "```\nter-\nabytes\n```"
    );
    let stream = format!(
        "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
        lines.replace('\n', ") Tj 0 -12 Td (")
    );
    let text = ptext(&stream, true);
    assert!(text.contains("Many terabytes with external access. Parallel failures in read-only two-phase client-server lock-free UTF-8 x86-64 API-ble."), "{text}");
    assert!(text.contains("```\nter-\nabytes\n```"), "{text}");
}

#[test]
fn numeric_superscripts_require_adjacent_raised_smaller_digits() {
    for (base, size, rise, gap, power, expected) in [
        ("10", 7, 4, 0, "10", "10^10"),
        ("10", 7, 4, 0, "-9", "10^-9"),
        ("10", 7, 4, 0, "-) Tj (6", "10^-6"),
        ("10", 7, 0, 0, "-6", "10-6"),
        ("2", 7, 5, 0, "32", "2^32"),
        ("word", 7, 4, 0, "1", "word1"),
        ("sentence.", 7, 4, 0, "1", "sentence.1"),
        ("id2", 7, 4, 0, "1", "id21"),
        ("10", 7, 0, 0, "10", "1010"),
        ("10", 10, 4, 0, "10", "1010"),
        ("10", 7, 4, 6, "10", "10 10"),
        ("10", 7, 4, 0, "x", "10x"),
    ] {
        let stream = format!(
            "BT /F1 10 Tf 60 700 Td ({base}) Tj /F1 {size} Tf {rise} Ts [{gap} ({power})] TJ ET\n",
            gap = -gap * 143
        );
        let text = ptext(&stream, true);
        assert_eq!(text, expected);
    }
}

#[test]
fn raised_footnotes_and_split_fences_are_literal() {
    for base in [
        "Version v1.2.3",
        "Table 12",
        "2025-11-07",
        "1,000",
        "id) Tj (2",
        "Figure 2",
        "Section 10",
        "Page 3",
        "Version 2",
    ] {
        for power in ["1", "3", "-6"] {
            let stream =
                format!("BT /F1 10 Tf 60 700 Td ({base}) Tj /F1 7 Tf 4 Ts ({power}) Tj 0 Ts /F1 10 Tf ( remains literal) Tj ET");
            let text = ptext(&stream, true);
            assert_eq!(
                text,
                format!("{}{power} remains literal", base.replace(") Tj (", ""))
            );
        }
    }
    let stream = "BT /F1 10 Tf 60 700 Td (`) Tj (``) Tj 0 -12 Td (10) Tj /F1 7 Tf 4 Ts (2) Tj 0 Ts /F1 10 Tf 0 -12 Td (```) Tj ET";
    let negative = stream.replace("(2) Tj", "(-) Tj (6) Tj");
    assert!(paper(&negative, None)
        .extract_page(0, true)
        .unwrap()
        .0
        .contains("10-6"));
    let text = ptext(stream, true);
    assert!(
        text.starts_with("```\n102\n") && text.ends_with("```"),
        "{text}"
    );
}

#[test]
fn english_wrap_patterns_require_prose_and_respect_compounds() {
    let lines="an example with other words. work-\nloads an-\nother un-\nlike Person-\nalized al-\nlows pa-\nrameters infrastruc-\nture communi-\ncation uncommit-\nted con-\nfigurations con-\ntains key-\nvalue re-\nsign re-\ncreation Client-\nserver\n```\nwork-\nloads\n```";
    let stream = format!(
        "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
        lines.replace('\n', ") Tj 0 -12 Td (")
    );
    let text = ptext(&stream, true);
    assert_eq!(text,"an example with other words. workloads another unlike Personalized allows parameters infrastructure communication uncommitted configurations contains key-value re-sign re-creation Client-server\n```\nwork-\nloads\n```");
    let stream = "BT /F1 10 Tf 60 700 Td (The measured la-) Tj 0 -18 Td (tency was low.) Tj ET";
    assert_eq!(ptext(stream, true), "The measured la-\n\ntency was low.");
}

#[test]
fn presentation_forms_expand_before_layout_and_superscript_binding() {
    let content="BT /F1 10 Tf 60 700 Td (oAers diAerent eDcient Ble C E F G) Tj 0 -12 Td (10) Tj /F1 7 Tf 4 Ts (H) Tj (9) Tj ET\nBT /F1 10 Tf 60 650 Td (10) Tj /F1 8 Tf 2 Ts [-200 (-) -200 (9)] TJ 0 Ts /F1 10 Tf ( = 1) Tj ET\nBT /F1 10 Tf 60 638 Td (10) Tj /F1 8 Tf 2 Ts [-200 (H) -200 (9)] TJ 0 Ts /F1 10 Tf ( = 1) Tj ET\n";
    let pdf = single_pdf("/F1 5 0 R", content, vec![
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Type /Encoding /Differences [65 /uniFB00 /uniFB01 /uniFB02 /uniFB03 /uniFB04 /uniFB05 /uniFB06 /minus] >> >>".into(),
    ]);
    assert_eq!(
        pdf.extract_page(0, true).unwrap().0,
        "offers different efficient file fl ffl st st\n10^-9\n\n10 - 9 = 1\n10 − 9 = 1"
    );
}

#[test]
fn f2_compounds_and_fenced_identifiers() {
    for (lines, expected) in [
        (
            "A readonly property and read-\nonly access",
            "read-only access",
        ),
        ("twophase and two-\nphase commit", "two-phase commit"),
        (
            "A custom-\nword here\n```\ncustomword\n```",
            "custom-word here",
        ),
        ("in-\nmemory web-\nbased on-\ndemand per-\nrequest real-\ntime end-\nto-end end-to-\nend low-\nlatency high-\nthroughput re-\nduce","in-memory web-based on-demand per-request real-time end-to-end end-to-end low-latency high-throughput reduce"),
        ("Resign and re-\nsign here", "re-sign"),
        ("Recreation and re-\ncreation here", "re-creation"),
        ("Subtract 123 -\n4 here", "123 - 4"),
        ("Encoded as UTF-\n8 text", "UTF-8 text"),
        ("A. MAR-\nTIN, B. DOE", "MAR-\nTIN"),
        (
            "there-\nfore guaran-\ntee con-\ntrol pro-\ngram ma-\nchine",
            "therefore guarantee control program machine",
        ),
    ] {
        let stream = format!(
            "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
            lines.replace('\n', ") Tj 0 -12 Td (")
        );
        let text = ptext(&stream, true);
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn overbar_requires_single_glyph_and_matching_position() {
    let stream = concat!(
        "q 1 0 0 1 60 706 cm 0 0 m 5.2 0 l S Q BT /F1 10 Tf 60 700 Td (x) Tj ET\n",
        "60 682 m 5 682 l S BT /F1 10 Tf 60 676 Td (y) Tj ET\n",
        "60 652 m 65.2 652 l S BT /F1 10 Tf 60 654 Td (z) Tj ET\n",
        "BT /F1 10 Tf 60 636 Td <AF> Tj 0 -6 Td (v) Tj ET\n"
    );
    let text = ptext(stream, false);
    assert_eq!(
        text.split_whitespace().collect::<Vec<_>>(),
        ["x̄", "y", "z", "v̄"]
    );
}

#[test]
fn soft_wrap_uses_prose_evidence_and_respects_fences() {
    let stream = concat!(
        "BT /F1 10 Tf 60 700 Td (Assembling a configu-) Tj 0 -12 Td (ration for read-) Tj ",
        "0 -12 Td (only access to the configuration.) Tj 0 -12 Td (The remain-) Tj ",
        "0 -12 Td (ing explicit discre\\255) Tj 0 -12 Td (tionary break.) Tj ",
        "0 -12 Td (la-) Tj 0 -12 Td (tency globally-) Tj 0 -12 Td (distributed two-) Tj 0 -12 Td (phase) Tj ",
        "0 -12 Td (```txt) Tj 0 -12 Td (remain-) Tj 0 -12 Td (ing) Tj 0 -12 Td (```) Tj ET\n"
    );
    for markdown in [true, false] {
        let text = paper(stream, None).extract_page(0, markdown).unwrap().0;
        assert!(
            text.contains("Assembling a configuration for read-only"),
            "{text}"
        );
        assert!(
            text.contains("The remaining explicit discretionary break."),
            "{text}"
        );
        assert!(
            text.contains("latency globally-distributed two-phase"),
            "{text}"
        );
        assert!(text.contains("```txt\nremain-\ning\n```"), "{text}");
    }
}

#[test]
fn table_with_narrow_cell_gaps_precedes_two_prose_columns() {
    let mut stream = String::new();
    for i in 0..4 {
        let y = 700 - i * 12;
        stream += &format!(
            "BT /F1 10 Tf 70 {y} Td (Database operation {i} with flag) Tj \
            250 0 Td (Condition {i}) Tj 70 0 Td (Replica information {i}) Tj ET\n"
        );
    }
    stream += "BT /F1 10 Tf 70 646 Td (Wrapped operation) Tj 250 0 Td (Condition) Tj 70 6 Td (Upper) Tj 0 -12 Td (Lower) Tj ET\n";
    for i in 0..5 {
        let y = 600 - i * 12;
        let topic = if i == 1 { "data" } else { "consistency" };
        stream += &format!(
            "BT /F1 10 Tf 60 {y} Td (Left {i} original prose about {topic}) Tj \
            260 0 Td (Right {i} continues the discussion) Tj ET\n"
        );
    }
    let text = ptext(&stream, true);
    assert!(
        text.find("Wrapped operation").unwrap() < text.find("Upper").unwrap()
            && text.find("Upper").unwrap() < text.find("Lower").unwrap(),
        "{text}"
    );
    assert!(
        text.find("Replica information 0").unwrap() < text.find("Database operation 1").unwrap(),
        "{text}"
    );
    assert!(
        text.find("Left 4").unwrap() < text.find("Right 0").unwrap(),
        "{text}"
    );
}

fn margin_paper(n: usize, make: impl Fn(usize) -> String) -> ReadOnlyPdf {
    let kids = (1..=n)
        .map(|i| format!("{} 0 R", 2 * i + 2))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects = vec![
        CATALOG.into(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>"),
        HELV.into(),
    ];
    for i in 1..=n {
        objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",3+2*i));
        let stream = make(i);
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}endstream",
            stream.len()
        ));
    }
    build_pdf(&objects)
}

#[test]
fn e2_chapters_and_columns() {
    let pdf = margin_paper(3, |i| {
        format!("BT /F1 10 Tf 60 750 Td (Chapter {i}) Tj 0 -20 Td (Product) Tj 250 0 Td (Price) Tj ET BT /F1 10 Tf 60 700 Td (Item {i}) Tj 250 0 Td (USD {i}) Tj ET BT /F1 10 Tf 60 49 Td (Published in the Proceedings of OSDI 2012) Tj 460 0 Td ({i}) Tj ET\n")
    });
    for i in 1..=3 {
        let text = pdf.extract_page(i - 1, true).unwrap().0;
        assert!(
            text.contains(&format!("Chapter {i}"))
                && text.contains("Product")
                && text.contains("Price")
                && !text.contains("OSDI"),
            "{text}"
        );
    }
}

#[test]
fn e2_recurring_title() {
    let pdf = margin_paper(3, |_| {
        "BT /F1 18 Tf 60 750 Td (Research report) Tj /F1 10 Tf 0 -100 Td (The body of this long report on technology and hardware.) Tj ET\n".into()
    });
    assert_eq!(
        pdf.extract_page(0, true).unwrap().1.as_deref(),
        Some("Research report")
    );
}

#[test]
fn e2_late_footer() {
    let pdf = margin_paper(11, |i| {
        let footer = if i >= 9 {
            "BT /F1 10 Tf 60 45 Td (Recurring footer) Tj ET"
        } else {
            ""
        };
        let digits = i
            .to_string()
            .chars()
            .map(|c| format!("({c}) Tj "))
            .collect::<String>();
        format!("BT /F1 10 Tf 60 650 Td (Body) Tj ET {footer} BT /F1 10 Tf 300 25 Td {digits}ET\n")
    });
    for i in 8..11 {
        assert_eq!(pdf.extract_page(i, false).unwrap().0, "Body");
    }
}

#[test]
fn independent_columns_and_paragraphs_preserve_hard_breaks() {
    let mut spans = Vec::new();
    for row in 0..8 {
        for (x0, text, width) in [
            if row == 7 {
                (60., "The final sentence ends in control on-", 165.)
            } else {
                (
                    60.,
                    "This is a full line of text about the first subject.",
                    220.,
                )
            },
            if row == 0 {
                (340., "demand is increasing in a separate market.", 210.)
            } else {
                (340., "Another paragraph about the second topic.", 210.)
            },
        ] {
            spans.push(Span {
                x0,
                x1: x0 + width,
                y: 700. - row as f32 * 14.,
                font_size: 10.,
                is_bold: false,
                text: text.to_owned(),
            });
        }
    }
    let (text, _) = format_lines(
        layout_lines(spans, 612.),
        612.,
        false,
        true,
        &HashSet::new(),
        None,
    );
    assert!(
        text.contains("control on-\n\ndemand is increasing"),
        "{text}"
    );
    let stream="BT /F1 10 Tf 60 700 Td (This paragraph finishes in control on-) Tj 0 -18 Td (demand is increasing elsewhere.) Tj ET";
    assert!(paper(stream, None)
        .extract_page(0, true)
        .unwrap()
        .0
        .contains("on-\n\ndemand"));
}
#[test]
fn e2_continuous_columns() {
    let mut stream = String::new();
    for i in 0..8 {
        let y = 700 - i * 14 - if i >= 4 { 45 } else { 0 };
        let extra = if i % 2 == 0 { " in detail" } else { "" };
        stream+=&format!("BT /F1 10 Tf 40 {y} Td (L{i} This paragraph explains logs{extra}.) Tj 280 0 Td (R{i} This paragraph covers recovery{extra}.) Tj ET\n");
    }
    let text = ptext(&stream, false);
    let labels = text
        .split_whitespace()
        .filter(|s| s.len() == 2 && s.starts_with(['L', 'R']))
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            "L0", "L1", "L2", "L3", "L4", "L5", "L6", "L7", "R0", "R1", "R2", "R3", "R4", "R5",
            "R6", "R7"
        ],
        "{text}"
    );
}

#[test]
fn e2_variable_specs() {
    let mut stream = String::new();
    for i in 0..6 {
        let extra = if i == 2 { " with accessories" } else { "" };
        stream+=&format!("BT /F1 10 Tf 40 {} Td (L{i} Product name and material description) Tj 280 0 Td (R{i} Specification for the standard model{extra}) Tj ET\n",700-i*14);
    }
    let text = ptext(&stream, false);
    for i in 0..5 {
        assert!(
            text.find(&format!("R{i}")).unwrap() < text.find(&format!("L{}", i + 1)).unwrap(),
            "{text}"
        );
    }
}
#[test]
fn xy_cut_separates_spanning_rows_before_reading_each_column() {
    let mut stream=String::from("BT /F1 18 Tf 180 740 Td (Understanding distributed systems) Tj ET\nBT /F1 10 Tf 260 722 Td (Author and coauthor) Tj ET\n");
    for (band, top) in [("Upper", 710), ("Lower", 630)] {
        for (side, x) in [("Left", 60), ("Right", 326)] {
            stream += &format!("BT /F1 13 Tf {x} {top} Td ({band} {side} heading) Tj ET\n");
            for i in 1..=4 {
                stream+=&format!("BT /F1 10 Tf {x} {} Td ({band} {side} {i} prose about replication and logs.) Tj ET\n",top-i*13);
            }
        }
        if band == "Upper" {
            stream+="BT /F1 10 Tf 170 645 Td (Figure spanning both columns of this scientific paper and its results) Tj ET\n";
        }
    }
    stream += "BT /F1 10 Tf 302 560 Td (12) Tj ET\n";
    let pdf = paper(&stream, None);
    for markdown in [true, false] {
        let (text, _) = pdf.extract_page(0, markdown).unwrap();
        let mut rest = text.as_str();
        for key in [
            "Understanding",
            "Author",
            "Upper Left heading",
            "Upper Left 4",
            "Upper Right heading",
            "Upper Right 4",
            "Figure spanning",
            "Lower Left heading",
            "Lower Left 4",
            "Lower Right heading",
            "Lower Right 4",
            "12",
        ] {
            rest = rest
                .split_once(key)
                .unwrap_or_else(|| panic!("missing or misordered {key}: {text}"))
                .1;
        }
    }
}

#[test]
fn xy_cut_reads_asymmetric_columns_and_keeps_spec_rows_paired() {
    for table in [false, true] {
        let mut stream = String::new();
        for i in 0..6 {
            let left = if table {
                "Product name and material description"
            } else if i % 2 == 0 {
                "A much wider line of prose discussing the implementation of logs"
            } else {
                "Short line about recovery"
            };
            let right = if table {
                "Specification for the standard model"
            } else {
                "Narrower prose on consistency"
            };
            let x = if table { 320 } else { 420 };
            stream += &format!("BT /F1 10 Tf 40 {} Td (L{i} {left}) Tj ET BT /F1 10 Tf {x} {} Td (R{i} {right}) Tj ET\n",700-i*14,700-i*14);
        }
        let (text, _) = paper(&stream, None).extract_page(0, false).unwrap();
        let labels: Vec<_> = text
            .split_whitespace()
            .filter(|s| s.len() == 2 && s.starts_with(['L', 'R']))
            .collect();
        if table {
            assert_eq!(
                labels,
                ["L0", "R0", "L1", "R1", "L2", "R2", "L3", "R3", "L4", "R4", "L5", "R5"],
                "{text}"
            );
        } else {
            assert_eq!(
                labels,
                ["L0", "L1", "L2", "L3", "L4", "L5", "R0", "R1", "R2", "R3", "R4", "R5"],
                "{text}"
            );
        }
    }
}

#[test]
fn xy_cut_keeps_aligned_data_and_indented_labels_in_row_order() {
    for (left, right) in [
        (
            "Account identifier number and name",
            "12345678901234567890123456789012345",
        ),
        ("Key", "A long explanation for the given key"),
        ("  - item", "    let value = parse_input_buffer;"),
    ] {
        let mut stream = String::new();
        for i in 0..5 {
            stream += &format!(
                "BT /F1 10 Tf 60 {} Td (L{i} {left}) Tj 270 0 Td (R{i} {right}) Tj ET\n",
                700 - i * 14
            );
        }
        let (text, _) = paper(&stream, None).extract_page(0, false).unwrap();
        assert!(
            text.find("R0").unwrap() < text.find("L1").unwrap(),
            "{text}"
        );
        assert!(
            text.find("R3").unwrap() < text.find("L4").unwrap(),
            "{text}"
        );
    }
}

fn assemble_pdf(objects: &[String], extra_trailer: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        let obj_num = idx + 1;
        out.extend_from_slice(format!("{obj_num} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    let extra = extra_trailer.unwrap_or("");
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn paper(content: &str, title: Option<&str>) -> ReadOnlyPdf {
    let objects = [
        CATALOG.into(),
        PAGES_1.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
        stream_object(content),
        HELV.into(),
        format!("<< /Title {} >>", title.unwrap_or("()")),
    ];
    ReadOnlyPdf::from_bytes(assemble_pdf(&objects, title.map(|_| "/Info 6 0 R"))).unwrap()
}

#[test]
fn type1_tex_math_only_changes_builtin_math_fonts() {
    let stream="BT /M 10 Tf 60 700 Td (earliest;latest:\\017) Tj /S 10 Tf (\\024\\025\\002) Tj /R 10 Tf (;:) Tj /D 10 Tf (;) Tj ET\n";
    let pdf = single_pdf("/M 5 0 R /S 6 0 R /R 7 0 R /D 8 0 R", stream, vec![
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+CMMI10 >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMSY9 >>".into(),
        HELV.into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI9 /Encoding << /Differences [59 /period] >> >>".into(),
    ]);
    assert_eq!(
        pdf.extract_page(0, true).unwrap().0,
        "earliest,latest.ε≤≥×;:."
    );
}

#[test]
fn running_margins_require_distinct_pages_and_matching_positions() {
    let pdf = margin_paper(4, |i| {
        let footer = if i == 4 { "Unique note" } else { "Journal" };
        format!("BT /F1 9 Tf 60 755 Td (Running header) Tj ET\nBT /F1 10 Tf 60 500 Td (Running header) Tj ET\nBT /F1 10 Tf 60 40 Td ({footer}) Tj 420 0 Td ({i}) Tj ET\n")
    });
    for i in 0..4 {
        let text = pdf.extract_page(i, true).unwrap().0;
        assert_eq!(text.matches("Running header").count(), 1);
        assert!(!text.contains("Journal"));
        assert_eq!(text.contains("Unique note"), i == 3);
    }
}

#[test]
fn of_two_page_numbers_only_the_lowest_is_a_running_footer() {
    // Repeated because the choice once followed a hash seed.
    for _ in 0..8 {
        let pdf = margin_paper(3, |i| {
            format!("BT /F1 10 Tf 60 500 Td (Body text) Tj ET\nBT /F1 10 Tf 60 45 Td ({i}) Tj ET\nBT /F1 10 Tf 480 20 Td ({i}) Tj ET\n")
        });
        for i in 0..3 {
            let page = pdf.pdf.pages().get(i).unwrap();
            let mut cache = FontCache::default();
            let mut ex = PageTextExtractor::new(page, pdf.pdf.xref(), &mut cache);
            ex.run_stream(page.page_stream().unwrap(), page.resources(), 0);
            strip_margins(&mut ex.spans, 792., i, pdf.learn_margins(3));
            let left: Vec<_> = ex.spans.iter().map(|s| (s.y, s.text.is_empty())).collect();
            assert_eq!(left, [(500., false), (45., false), (20., true)]);
        }
    }
}

#[test]
fn literal_hashes_and_math_are_body_text() {
    let stream=format!("BT /F1 16 Tf 72 30 Td (Unique footer) Tj ET\nBT /F1 16 Tf 72 700 Td (# fragments # directories) Tj ET\nBT /F1 18 Tf 72 650 Td (x = y + z) Tj ET\nBT /F1 16 Tf 72 600 Td (Real heading) Tj ET\nBT /F1 10 Tf 72 560 Td ({}) Tj ET\n","ordinary prose ".repeat(8));
    let pdf = paper(&stream, None);
    let (text, title) = pdf.extract_page(0, true).unwrap();
    assert!(text.starts_with("\\# fragments # directories"));
    assert!(text.ends_with("Unique footer"));
    assert_eq!(title.as_deref(), Some("Real heading"));
    assert_eq!(text.lines().filter(|l| l.starts_with('#')).count(), 1);
    assert!(pdf
        .extract_page(0, false)
        .unwrap()
        .0
        .starts_with("# fragments"));
}

#[test]
fn dense_upper_table_does_not_vote_on_staggered_lower_columns() {
    let mut stream = String::new();
    for i in 0..10 {
        stream += &format!(
            "BT /F1 9 Tf 60 {} Td (Cell {i}) Tj 310 0 Td (Value {i}) Tj ET\n",
            700 - i * 12
        );
    }
    for i in 0..6 {
        stream+=&format!("BT /F1 10 Tf 60 {} Td (Left {i} text of the article about engineering) Tj ET\nBT /F1 10 Tf 310 {} Td (Right {i} text of the article about engineering) Tj ET\n",540-i*13,535-i*13);
    }
    let text = ptext(&stream, true);
    assert!(text.find("Value 0").unwrap() < text.find("Cell 1").unwrap());
    assert!(
        text.find("Left 5").unwrap() < text.find("Right 0").unwrap(),
        "{text}"
    );
}

#[test]
fn paper_title_prefers_metadata_then_largest_real_heading() {
    let content = concat!(
        "BT /F1 24 Tf 72 750 Td (Abstract) Tj ET\n",
        "BT /F1 14 Tf 72 700 Td (Introduction) Tj ET\n",
        "BT /F1 18 Tf 72 650 Td (Title on Page) Tj ET\n",
        "BT /F1 18 Tf 72 629 Td (Second Line) Tj ET\n",
        "BT /F1 10 Tf 72 600 Td (A paragraph long enough to determine the body font size and serve as an example.) Tj ET\n",
    );
    for (info, expected) in [
        (None, "Title on Page Second Line"),
        (Some("()"), "Title on Page Second Line"),
        (Some("(How to create a .PDF)"), "How to create a .PDF"),
        (Some("(paper.dvi)"), "Title on Page Second Line"),
        (Some("(report.TEX)"), "Title on Page Second Line"),
        (Some("(report.ps)"), "Title on Page Second Line"),
        (Some("(report.eps)"), "Title on Page Second Line"),
        (Some("(report.pdf)"), "Title on Page Second Line"),
        (Some("(report.doc)"), "Title on Page Second Line"),
        (Some("(report.docx)"), "Title on Page Second Line"),
        (
            Some("(Microsoft Word - draft)"),
            "Title on Page Second Line",
        ),
        (Some("(Node.js Guide)"), "Node.js Guide"),
        (
            Some("(SQLite 3.22.0 Release Notes)"),
            "SQLite 3.22.0 Release Notes",
        ),
        (Some("<FEFF00430061006600E9>"), "Café"),
    ] {
        let pdf = paper(content, info);
        let (_, heading) = pdf.extract_page(0, false).unwrap();
        assert_eq!(pdf.metadata_title().or(heading).as_deref(), Some(expected));
    }
}

#[test]
fn long_wrapped_title_precedes_prose_suppression() {
    let first = "Understanding the Structure of Complex Networks";
    let second = "Through the Study of Distributed Algorithms";
    let content=format!("BT /F1 20 Tf 72 750 Td ({first}) Tj ET\nBT /F1 20 Tf 72 726 Td ({second}) Tj ET\nBT /F1 10 Tf 72 600 Td ({}) Tj ET\n","ordinary body text ".repeat(8));
    assert_eq!(
        paper(&content, None).extract_page(0, true).unwrap().1,
        Some(format!("{first} {second}"))
    );
}

#[test]
fn paper_axis_labels_columns_and_justified_text_stay_distinct() {
    let content = concat!(
        "BT /F1 18 Tf 0 1 -1 0 24 430 Tm (A) Tj (x) Tj (i) Tj (s) Tj ET\n",
        "BT /F1 18 Tf 0 1 -1 0 24 600 Tm (Label) Tj ET\n",
        "BT /F1 20 Tf 72 780 Td (E = mc2) Tj ET\n",
        "BT /F1 16 Tf 72 750 Td (x + y) Tj ET\n",
        "BT /F1 16 Tf 72 720 Td (Z) Tj ET\n",
        "BT /F1 16 Tf 72 650 Td (Model) Tj 100 0 Td (Score) Tj 100 0 Td (Rank) Tj ET\n",
        "BT /F1 10 Tf 72 630 Td (Small) Tj 100 0 Td (3) Tj 100 0 Td (2) Tj ET\n",
        "BT /F1 10 Tf 72 610 Td (Large) Tj 100 0 Td (7) Tj 100 0 Td (1) Tj ET\n",
        "BT /F1 10 Tf 72 540 Td (Justified) Tj 64 0 Td (words in a long paragraph of ordinary body text.) Tj ET\n",
    );
    let (text, title) = paper(content, None).extract_page(0, true).unwrap();
    assert!(
        text.contains("Axis")
            && text
                .lines()
                .filter(|l| l.contains("Axis"))
                .all(|l| !l.contains('\t')),
        "{text}"
    );
    assert!(text.contains("Model\tScore\tRank"), "{text}");
    assert!(text.contains("Small\t3\t2"), "{text}");
    assert!(text.contains("Justified words"), "{text}");
    assert!(!text.contains('#'), "{text}");
    assert_eq!(title, None);
}

#[test]
fn extracts_outlines_with_page_destinations_and_utf16be_titles() {
    let content1 = "BT /F1 18 Tf 72 720 Td (Title One) Tj ET\n";
    let content2 = "BT /F1 12 Tf 72 720 Td (Second Page Body) Tj ET\n";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 9 0 R >> >> /Contents 5 0 R >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 9 0 R >> >> /Contents 6 0 R >>".to_string(),
        stream_object(content1),
        stream_object(content2),
        "<< /Type /Outlines /First 8 0 R /Last 10 0 R >>".to_string(),
        "<< /Title (Introduction) /Parent 7 0 R /Next 10 0 R /Dest [3 0 R /Fit] >>".to_string(),
        HELV.into(),
        "<< /Title <FEFF0041007000700065006E006400690078> /Parent 7 0 R /Prev 8 0 R /A << /S /GoTo /D [4 0 R /Fit] >> >>".to_string(),
    ];
    let bytes = assemble_pdf(&objects, None);
    let pdf = ReadOnlyPdf::from_bytes(bytes).expect("valid PDF");
    assert_eq!(pdf.page_count(), 2);
    let outline = pdf.extract_outline(3, 64).expect("outline present");
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "Introduction");
    assert_eq!(outline[0].page_index, Some(0));
    assert_eq!(outline[1].title, "Appendix");
    assert_eq!(outline[1].page_index, Some(1));
}

#[test]
fn xy_cut_splits_two_column_layout_into_column_reading_order() {
    let mut spans = Vec::new();
    for row in 0..5 {
        let y = 700.0 - row as f32 * 14.0;
        spans.push(Span {
            x0: 60.0,
            x1: 260.0,
            y,
            font_size: 10.0,
            is_bold: false,
            text: format!("Left line {row}"),
        });
        spans.push(Span {
            x0: 340.0,
            x1: 540.0,
            y,
            font_size: 10.0,
            is_bold: false,
            text: format!("Right line {row}"),
        });
    }
    let (text, _) = format_lines(
        layout_lines(spans, 612.),
        612.,
        false,
        true,
        &HashSet::new(),
        None,
    );
    let left4 = text.find("Left line 4").unwrap();
    let right0 = text.find("Right line 0").unwrap();
    assert!(
        left4 < right0,
        "left column must complete before right column starts:\n{text}"
    );
}

#[test]
fn glyph_name_lookup_decodes_greek_ligatures_and_uni_hex() {
    assert_eq!(glyph_name_to_unicode("beta").as_deref(), Some("β"));
    assert_eq!(glyph_name_to_unicode("fi").as_deref(), Some("fi"));
    assert_eq!(glyph_name_to_unicode("uni03A3").as_deref(), Some("Σ"));
    assert_eq!(glyph_name_to_unicode("A").as_deref(), Some("A"));
}

#[test]
fn extracts_type0_cid_tounicode_cjk_stream_and_widths() {
    let cmap = concat!(
        "/CIDInit /ProcSet findresource begin\n",
        "12 dict begin\n",
        "begincmap\n",
        "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n",
        "/CMapName /Adobe-Identity-UCS def\n",
        "/CMapType 2 def\n",
        "1 begincodespacerange\n",
        "<0000> <FFFF>\n",
        "endcodespacerange\n",
        "5 beginbfchar\n",
        "<0001> <4E2D>\n",
        "<0002> <6587>\n",
        "<0003> <0020>\n",
        "<0004> <6D4B>\n",
        "<0005> <8BD5>\n",
        "endbfchar\n",
        "endcmap\n",
        "CMapName currentdict /CMap defineresource pop\n",
        "end\n",
        "end\n",
    );
    // "<000100020003> -50 <00040005>" -> "中文 测试" with explicit CID widths.
    let content = "BT /F1 12 Tf 72 720 Td [<000100020003> -50 <00040005>] TJ ET\n";
    let pdf = single_pdf("/F1 5 0 R", content, vec![
        "<< /Type /Font /Subtype /Type0 /BaseFont /NotoSansCJK /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>".to_string(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /NotoSansCJK /DW 1000 /W [3 [500]] /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>".to_string(),
        stream_object(cmap),
    ]);
    let (text, _) = pdf.extract_page(0, false).expect("extract CJK page");
    assert_eq!(text.trim(), "中文 测试");
}

#[test]
fn extracts_rotated_90_and_270_pages_in_upright_reading_order() {
    // /Rotate 90 (90 deg CW): upright horizontal text uses `0 1 -1 0 rx ry Tm`.
    // Smaller rx sits near the top of the rotated page; larger ry advances right.
    let content_90 = concat!(
        "BT /F1 18 Tf 0 1 -1 0 72 72 Tm (First Heading) Tj ET\n",
        "BT /F1 12 Tf 0 1 -1 0 110 72 Tm [(Rotated) -280 (Body) -280 (Line)] TJ ET\n",
    );
    // /Rotate 270 (270 deg CW = 90 deg CCW): upright text uses `0 -1 1 0 rx ry Tm`.
    // Larger rx sits near the top of the rotated page; smaller ry advances right.
    let content_270 = concat!(
        "BT /F1 18 Tf 0 -1 1 0 540 720 Tm (Top 270) Tj ET\n",
        "BT /F1 12 Tf 0 -1 1 0 500 720 Tm (Bottom 270) Tj ET\n",
    );
    let objects = vec![
        CATALOG.into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 270 /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".to_string(),
        stream_object(content_90),
        stream_object(content_270),
        HELV.into(),
    ];
    let pdf = build_pdf(&objects);

    let (page0, _) = pdf.extract_page(0, false).expect("extract /Rotate 90 page");
    let h_pos = page0.find("First Heading").expect("missing heading");
    let b_pos = page0
        .find("Rotated Body Line")
        .unwrap_or_else(|| panic!("expected intact rotated body line, got:\n{page0}"));
    assert!(
        h_pos < b_pos,
        "heading must precede body on /Rotate 90 page:\n{page0}"
    );

    let (page1, _) = pdf
        .extract_page(1, false)
        .expect("extract /Rotate 270 page");
    let top_pos = page1.find("Top 270").expect("missing top 270");
    let bot_pos = page1.find("Bottom 270").expect("missing bottom 270");
    assert!(
        top_pos < bot_pos,
        "top line must precede bottom line on /Rotate 270 page:\n{page1}"
    );
}

#[test]
fn resolves_outlines_through_names_dests_tree_and_catalog_dests() {
    let content1 = "BT /F1 12 Tf 72 720 Td (Page One) Tj ET\n";
    let content2 = "BT /F1 12 Tf 72 720 Td (Page Two) Tj ET\n";
    let content3 = "BT /F1 12 Tf 72 720 Td (Page Three) Tj ET\n";
    let objects = vec![
        // 1: Catalog with both PDF 1.1 /Dests dict and PDF 1.2+ /Names -> /Dests tree
        "<< /Type /Catalog /Pages 2 0 R /Outlines 9 0 R /Dests << /IntroDest [3 0 R /Fit] >> /Names << /Dests 13 0 R >> >>".to_string(),
        // 2: Pages
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
        // 3..5: Pages 0, 1, 2
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 6 0 R >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 7 0 R >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 8 0 R >>".to_string(),
        // 6..8: Page content streams
        stream_object(content1),
        stream_object(content2),
        stream_object(content3),
        // 9: Outlines root
        "<< /Type /Outlines /First 10 0 R /Last 12 0 R >>".to_string(),
        // 10: Item 1 via /Dests catalog /Name
        "<< /Title (Cover) /Parent 9 0 R /Next 11 0 R /Dest /IntroDest >>".to_string(),
        // 11: Item 2 via /Names -> /Dests leaf array
        "<< /Title (Chapter Two) /Parent 9 0 R /Prev 10 0 R /Next 12 0 R /Dest (chap-two) >>".to_string(),
        // 12: Item 3 via /GoTo /D pointing to /Names -> /Dests destination dict
        "<< /Title (Chapter Three) /Parent 9 0 R /Prev 11 0 R /A << /S /GoTo /D (chap-three) >> >>".to_string(),
        // 13: /Names /Dests root node with /Kids
        "<< /Kids [14 0 R] >>".to_string(),
        // 14: /Names /Dests leaf node
        "<< /Names [(chap-two) [4 0 R /XYZ 0 720 0] (chap-three) << /D [5 0 R /Fit] >>] >>".to_string(),
        // 15: Font
        HELV.into(),
    ];
    let pdf = build_pdf(&objects);
    let outline = pdf.extract_outline(3, 64).expect("outline present");
    assert_eq!(outline.len(), 3);
    assert_eq!(outline[0].title, "Cover");
    assert_eq!(outline[0].page_index, Some(0));
    assert_eq!(outline[1].title, "Chapter Two");
    assert_eq!(outline[1].page_index, Some(1));
    assert_eq!(outline[2].title, "Chapter Three");
    assert_eq!(outline[2].page_index, Some(2));
}

#[test]
fn round5_pdf_markdown_escapes_link_brackets_for_find() {
    let stream = "BT /F1 12 Tf 72 720 Td (callbacks[i]\\(payload\\) and arr[0]) Tj ET\n";
    let pdf = single_pdf("/F1 5 0 R", stream, vec![HELV.into()]);
    let (md, _) = pdf.extract_page(0, true).expect("markdown page");
    assert!(md.contains(r"callbacks\[i\](payload)"), "{md}");
    assert!(md.contains("arr[0]"), "{md}");
    let find = crate::extract::find::apply_find(
        &md,
        "payload",
        crate::extract::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(find.result.total_matches, 1);

    let (plain, _) = pdf.extract_page(0, false).expect("plain page");
    assert!(plain.contains("callbacks[i](payload)"), "{plain}");

    // Rotated / vertical figure labels also escape Markdown link brackets.
    let rotated_stream = "BT /F1 12 Tf 72 720 Td (Body text) Tj 0 1 -1 0 40 400 Tm (axis[i]\\(fig_payload\\)) Tj ET\n";
    let rot_pdf = single_pdf("/F1 5 0 R", rotated_stream, vec![HELV.into()]);
    let (rot_md, _) = rot_pdf
        .extract_page(0, true)
        .expect("rotated markdown page");
    assert!(rot_md.contains(r"axis\[i\](fig_payload)"), "{rot_md}");
    let rot_find = crate::extract::find::apply_find(
        &rot_md,
        "fig_payload",
        crate::extract::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(rot_find.result.total_matches, 1);

    let (rot_plain, _) = rot_pdf.extract_page(0, false).expect("rotated plain page");
    assert!(rot_plain.contains("axis[i](fig_payload)"), "{rot_plain}");
}

/// A font whose code 0x41 reads as `letter`.
fn remapped_font(letter: &str) -> String {
    format!("<< /Type /Font /Subtype /Type1 /BaseFont /Test /Encoding << /Differences [65 /{letter}] >> >>")
}

fn stream_object(content: &str) -> String {
    format!(
        "<< /Length {} >>\nstream\n{content}endstream",
        content.len()
    )
}

#[test]
fn inline_fonts_keep_their_own_encodings() {
    let (alpha, beta) = (remapped_font("alpha"), remapped_font("beta"));
    let fonts = format!("/Font << /F1 {alpha} /F2 {beta} >>");
    let content = "BT /F1 12 Tf 72 720 Td (A) Tj /F2 12 Tf 0 -40 Td (A) Tj ET\n";
    for (name, resources, extra) in [
        (
            "indirect fonts",
            "<< /Font << /F1 5 0 R /F2 6 0 R >> >>",
            vec![alpha.clone(), beta.clone()],
        ),
        (
            "inline in indirect resources",
            "5 0 R",
            vec![format!("<< {fonts} >>")],
        ),
        ("inline in the page", &format!("<< {fonts} >>"), vec![]),
    ] {
        let mut objects = vec![
            CATALOG.into(),
            PAGES_1.into(),
            page_obj(resources, 4),
            stream_object(content),
        ];
        objects.extend(extra);
        let pdf = build_pdf(&objects);
        let text = pdf.extract_page(0, false).unwrap().0;
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            ["α", "β"],
            "{name}"
        );
    }
}

#[test]
fn a_form_reuses_a_font_name_without_borrowing_the_page_font() {
    let form = |resources: &str| {
        let content = "BT /F1 12 Tf 72 600 Td (A) Tj ET\n";
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] {resources} /Length {} >>\nstream\n{content}endstream", content.len())
    };
    let objects = [
        CATALOG.into(),
        PAGES_1.into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {} >> /XObject << /X1 5 0 R /X2 6 0 R >> >> /Contents 4 0 R >>",
            remapped_font("alpha")
        ),
        stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET /X1 Do 1 0 0 1 0 -100 cm /X2 Do BT 72 400 Td (A) Tj ET\n"),
        form(&format!("/Resources << /Font << /F1 {} >> >>", remapped_font("beta"))),
        form(""),
    ];
    let pdf = build_pdf(&objects);
    let text = pdf.extract_page(0, false).unwrap().0;
    assert_eq!(
        text.split_whitespace().collect::<Vec<_>>(),
        ["α", "β", "α", "α"]
    );
}

#[test]
fn words_on_late_pages_do_not_undo_a_join_on_an_early_page() {
    let mut objects = vec![CATALOG.into(), String::new(), HELV.into()];
    let mut kids = Vec::new();
    for page in 0..=VOCABULARY_PAGES {
        let body = match page {
            0 => "BT /F1 10 Tf 72 700 Td (The operators bought most of the traded men-) Tj 0 -12 Td (gen on the open market during the last year.) Tj ET\n",
            1 => "BT /F1 10 Tf 72 700 Td (All mengen are listed here.) Tj ET\n",
            VOCABULARY_PAGES => "BT /F1 10 Tf 72 700 Td (Two men met gen planners.) Tj ET\n",
            _ => "BT /F1 10 Tf 72 700 Td (Nothing to report.) Tj ET\n",
        };
        kids.push(format!("{} 0 R", objects.len() + 1));
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            objects.len() + 2
        ));
        objects.push(stream_object(body));
    }
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        kids.len()
    );
    let pdf = build_pdf(&objects);
    let (text, _) = pdf.extract_page(0, true).unwrap();
    assert!(text.contains("traded mengen on the open market"), "{text}");
}

#[test]
fn heavy_documents_stop_after_the_content_budget_but_keep_their_first_pages() {
    const PAGES: usize = 6;
    let body = "BT /F1 10 Tf 72 700 Td (One of six equal pages.) Tj ET\n";
    let kids: Vec<_> = (0..PAGES).map(|i| format!("{} 0 R", 4 + i * 2)).collect();
    let mut objects = vec![
        CATALOG.into(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {PAGES} >>",
            kids.join(" ")
        ),
        HELV.into(),
    ];
    for _ in 0..PAGES {
        objects.push(page_obj("<< /Font << /F1 3 0 R >> >>", objects.len() + 2));
        objects.push(stream_object(body));
    }
    let pdf = build_pdf(&objects);
    let page = pdf.pdf.pages()[0].page_stream().unwrap().len();
    assert_eq!(pdf.pages_within(100, 1, page * PAGES), PAGES);
    assert_eq!(pdf.pages_within(5, 1, page * PAGES), 5);
    assert_eq!(pdf.pages_within(100, 1, page * 4), 4);
    assert_eq!(pdf.pages_within(100, 3, 0), 3);
    assert_eq!(pdf.pages_within(2, 3, 0), 2);
}

#[test]
fn retained_pages_match_interpreting_every_page_again() {
    // Running heads, a page break inside a word, rotated labels and an inline image.
    let bodies = [
        "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -628 Td (A paragraph near the foot of the first page is long) Tj 0 -12 Td (enough to wrap and ends with a hyphen in implemen-) Tj ET\n",
        "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -40 Td (tation of a paragraph that goes on for a while here) Tj 0 -12 Td (and then goes on for one more full line of its text.) Tj ET\n",
        "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -40 Td (Body \\(implementation\\)) Tj 0 1 -1 0 40 400 Tm (axis[i]) Tj ET\nBI /W 1 /H 1 /BPC 8 /CS /G ID x EI\n",
    ];
    let mut objects = vec![
        CATALOG.into(),
        "<< /Type /Pages /Kids [4 0 R 6 0 R 8 0 R] /Count 3 >>".to_string(),
        HELV.into(),
    ];
    for body in bodies {
        objects.push(page_obj("<< /Font << /F1 3 0 R >> >>", objects.len() + 2));
        objects.push(stream_object(body));
    }
    let bytes = assemble_pdf(&objects, None);
    let open = |budget| {
        let mut pdf = ReadOnlyPdf::from_bytes(bytes.clone()).unwrap();
        pdf.retained_page_bytes = budget;
        pdf
    };
    let read = |pdf: &ReadOnlyPdf| -> Vec<_> {
        (0..3)
            .map(|i| {
                (
                    pdf.extract_page_checked(i, true).unwrap(),
                    pdf.page_has_images(i),
                )
            })
            .collect()
    };
    let kept = |pdf: &ReadOnlyPdf| {
        pdf.learn_margins(3);
        let prepared = pdf.analysis.get().unwrap().prepared.borrow();
        prepared.iter().filter(|page| page.is_some()).count()
    };
    let (all, none) = (open(usize::MAX), open(0));
    assert_eq!((kept(&all), kept(&none)), (3, 0));
    let expected = read(&none);
    assert!(
        !expected
            .iter()
            .any(|((text, ..), _)| text.contains("Running head")),
        "{expected:?}"
    );
    let ((first, ..), _) = &expected[0];
    assert!(first.trim_end().ends_with("implementation"), "{first}");
    assert_eq!(
        expected.iter().map(|page| page.1).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert_eq!(read(&all), expected);
    // Each page is handed over once, and later reads interpret it again.
    assert_eq!(kept(&all), 0);
    assert_eq!(read(&all), expected);
}

#[test]
fn text_read_before_an_xref_repair_is_read_again() {
    let page = |resources: &str, content: u8| {
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << {resources} >> /Contents {content} 0 R >>")
    };
    let form = "BT /F1 12 Tf 72 600 Td (A) Tj ET\n";
    let objects = [
        CATALOG.into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
        page("/Font << /F1 8 0 R >> /XObject << /Unused 13 0 R >>", 6),
        page("/Font << /F1 8 0 R >> /ExtGState << /G << /ca 9 0 R >> >> /XObject << /Form 10 0 R >>", 7),
        page("/Font << /F1 11 0 R >>", 6),
        stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
        stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET /Form Do q /G gs BT 72 500 Td (AAAA) Tj ET Q\n"),
        remapped_font("alpha"),
        "0".to_string(),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources 12 0 R /Length {} >>\nstream\n{form}endstream", form.len()),
        remapped_font("beta"),
        "<< /Font << /F1 14 0 R >> >>".to_string(),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream".to_string(),
        remapped_font("gamma"),
    ];
    let intact = assemble_pdf(&objects, None);
    let table = intact.windows(6).rposition(|w| w == b"xref\n0").unwrap();
    let first_row = table + "xref\n0 15\n".len();
    let row = |object: usize| first_row + 20 * object..first_row + 20 * object + 10;
    let read = |bytes: Vec<u8>| {
        let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
        [0, 1, 2].map(|i| {
            (
                pdf.extract_page_checked(i, false).unwrap(),
                pdf.page_has_images(i),
            )
        })
    };
    let expected = read(intact.clone());
    let words = |page: usize| -> Vec<&str> {
        let ((text, ..), _) = &expected[page];
        text.split_whitespace().collect()
    };
    assert_eq!(
        [words(0), words(1), words(2)],
        [vec!["α"], vec!["α", "γ"], vec!["β"]]
    );
    assert!(expected[1].0 .2, "transparent text is reported");

    // Offset 3 holds no object, which makes hayro rebuild the table.
    let broken = |bytes: &mut Vec<u8>, object| bytes[row(object)].copy_from_slice(b"0000000003");
    let missing = |bytes: &mut Vec<u8>, object| bytes[row(object).end + 7] = b'f';
    type Damage<'a> = &'a dyn Fn(&mut Vec<u8>);
    let cases: [(&str, Damage<'_>); 5] = [
        ("transparency missing until the next page is read", &|b| {
            missing(b, 9);
            broken(b, 11);
        }),
        ("wrong types, same object count", &|b| {
            b[row(9)].copy_from_slice(&intact[row(12)]);
            b[row(12)].copy_from_slice(&intact[row(9)]);
            broken(b, 11);
        }),
        ("form resources missing until the next page is read", &|b| {
            missing(b, 12);
            broken(b, 11);
        }),
        // The first page is finished before its images are looked up.
        ("transparency missing until an image is looked up", &|b| {
            missing(b, 9);
            broken(b, 13);
        }),
        ("form resources missing until an image is looked up", &|b| {
            missing(b, 12);
            broken(b, 13);
        }),
    ];
    for (name, damage) in cases {
        let mut bytes = intact.clone();
        damage(&mut bytes);
        assert_eq!(read(bytes), expected, "{name}");
    }

    // The table must be rebuilt, and the last update was cut off after an object header.
    let mut bytes = intact;
    let startxref = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
    bytes.truncate(startxref);
    for cut in ["7 0 obj", "8 0 obj\n", "2 0 obj <<", "7 0 obj ("] {
        let mut bytes = bytes.clone();
        bytes.extend_from_slice(cut.as_bytes());
        assert_eq!(read(bytes), expected, "{cut:?}");
    }
}

#[test]
fn fonts_share_the_parts_they_refer_to() {
    let cmap =
        "1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfchar <41> <03B1> endbfchar\n";
    let font = "<< /Type /Font /Subtype /Type0 /BaseFont /T /Encoding /90ms-RKSJ-H /DescendantFonts [<< /Subtype /CIDFontType0 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> /W 6 0 R >>]";
    let objects = [
        CATALOG.into(),
        PAGES_1.into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font} >> /F2 {font} >> /F3 {font} /ToUnicode 5 0 R >> /F4 {font} /ToUnicode 5 0 R >> >> >> /Contents 4 0 R >>"),
        stream_object("BT /F1 12 Tf 72 720 Td (A) Tj /F2 12 Tf 0 -40 Td (A) Tj /F3 12 Tf 0 -40 Td (A) Tj /F4 12 Tf 0 -40 Td (A) Tj ET\n"),
        stream_object(cmap),
        "[0 [500 600 700]]".to_string(),
    ];
    let pdf = build_pdf(&objects);
    let text = pdf.extract_page(0, false).unwrap().0;
    assert_eq!(
        text.split_whitespace().collect::<Vec<_>>(),
        ["A", "A", "α", "α"]
    );
    let cache = pdf.font_cache.borrow();
    assert_eq!((cache.fonts.len(), cache.cmaps.len()), (4, 1));
    let shared: HashSet<_> = cache
        .fonts
        .values()
        .map(|font| {
            (
                Arc::as_ptr(font.encoding_cmap.as_ref().unwrap()),
                Arc::as_ptr(font.cid_widths.as_ref().unwrap()),
            )
        })
        .collect();
    assert_eq!(shared.len(), 1);
}

#[test]
fn a_shared_cmap_is_parsed_again_after_an_xref_repair() {
    let page = |font: u8, content: u8, extra: &str| {
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font} 0 R >> {extra} >> /Contents {content} 0 R >>")
    };
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Test /ToUnicode 9 0 R >>".to_string();
    let cmap =
        "1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfchar <41> <03B1> endbfchar";
    let hex: String = cmap.bytes().map(|b| format!("{b:02x}")).collect();
    let objects = [
        CATALOG.into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        page(7, 5, ""),
        page(8, 6, "/XObject << /Image 11 0 R >>"),
        stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
        stream_object("/Image Do BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
        font.clone(),
        font,
        // Without its filter, the stream reads as an empty CMap.
        format!(
            "<< /Filter 10 0 R /Length {} >>\nstream\n{hex}\nendstream",
            hex.len()
        ),
        "/ASCIIHexDecode".to_string(),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream"
            .to_string(),
    ];
    let read = |bytes: Vec<u8>| {
        let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
        [0, 1].map(|i| pdf.extract_page(i, false).unwrap().0.trim().to_string())
    };
    let mut bytes = assemble_pdf(&objects, None);
    assert_eq!(read(bytes.clone()), ["α", "α"]);
    let table = bytes.windows(6).rposition(|w| w == b"xref\n0").unwrap();
    let row = |object: usize| table + "xref\n0 12\n".len() + 20 * object;
    bytes[row(10) + 17] = b'f';
    bytes[row(11)..row(11) + 10].copy_from_slice(b"0000000003");
    assert_eq!(read(bytes)[1], "α");
}

#[test]
fn image_xobject_is_detected_in_sixth_sibling_form() {
    let mut objects = vec![
        CATALOG.into(),
        PAGES_1.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F1 5 0 R /F2 6 0 R /F3 7 0 R /F4 8 0 R /F5 9 0 R /F6 10 0 R >> >> /Contents 4 0 R >>".to_string(),
        stream_object("/F6 Do\n"),
    ];
    // Five sibling Form XObjects with their own local /Resources and no image.
    for _ in 0..5 {
        objects.push(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /Font << >> >> /Length 0 >>\nstream\n\nendstream".to_string(),
        );
    }
    // Sixth sibling Form XObject references an Image XObject (obj 11).
    objects.push(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /Im1 11 0 R >> >> /Length 0 >>\nstream\n\nendstream".to_string(),
    );
    objects.push(
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream"
            .to_string(),
    );
    let bytes = assemble_pdf(&objects, None);
    let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
    assert!(pdf.page_has_images(0));
}

#[test]
fn cyclic_dest_and_name_tree_work_budget_terminate_cleanly() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R /Names << /Dests 6 0 R >> >>".to_string(),
        PAGES_1.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
        "<< /Type /Outlines /First 5 0 R /Last 5 0 R >>".to_string(),
        "<< /Title (Loop) /Parent 4 0 R /Dest 5 0 R /D 5 0 R >>".to_string(),
        "<< /Names [(a) [3 0 R /Fit] (b) [3 0 R /Fit] (c) [3 0 R /Fit]] >>".to_string(),
    ];
    let bytes = assemble_pdf(&objects, None);
    let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
    // Cyclic /D destination dict resolves safely to None without overflowing the stack.
    let xref = pdf.pdf.xref();
    let cyclic = xref.get::<Dict<'_>>(ObjectIdentifier::new(5, 0)).unwrap();
    assert_eq!(
        resolve_dest_object(Object::Dict(cyclic), pdf.page_index_map(), &HashMap::new()),
        None
    );

    // Name-tree work budget stops traversal once exhausted.
    let tree = xref.get::<Dict<'_>>(ObjectIdentifier::new(6, 0)).unwrap();
    let mut out = HashMap::new();
    let mut budget = 2usize; // 1 for the node + 1 for the first /Names entry.
    walk_dest_name_tree(&tree, &mut out, 0, &mut budget);
    assert_eq!(out.len(), 1);
    assert_eq!(budget, 0);
}

#[test]
fn mac_roman_and_win_ansi_single_byte_decoding() {
    let diffs = HashMap::new();
    let decode = |enc: BaseEncoding, bytes: &[u8]| -> String {
        let mut out = String::new();
        for &b in bytes {
            push_single_byte(b, &diffs, enc, &mut out);
        }
        out
    };
    assert_eq!(
        decode(
            BaseEncoding::MacRoman,
            &[0xDE, 0xDF, 0xA7, 0xAE, 0xAA, 0xA5, 0xD2, 0xD3, 0xD4, 0xD5, 0xCA, 0xF0]
        ),
        "ﬁﬂßÆ™•“”‘’ "
    );
    assert_eq!(
        decode(
            BaseEncoding::WinAnsi,
            &[0x80, 0x81, 0x8D, 0x8F, 0x90, 0x9D, 0x99, 0xA0]
        ),
        "€™ "
    );
}

#[test]
fn two_column_page_with_embedded_tables_keeps_column_order_over_internal_table_gap() {
    // Left column (x = 42..285): Table 2 (3-column internal table with wide cell gap at x~215)
    // followed by a footnote and Table 3 title.
    // Right column (x = 315..560): Table 4 (3-column table) followed by prose and bullets.
    // The uninterrupted central gutter (285..315) must split left/right columns instead of
    // letting internal table-cell gaps at x~215 outvote it in `baseline_gutter`.
    let mut spans = Vec::new();
    let mut push = |x0: f32, x1: f32, y: f32, font_size: f32, is_bold: bool, text: &str| {
        spans.push(Span {
            x0,
            x1,
            y,
            font_size,
            is_bold,
            text: text.to_string(),
        });
    };
    // Left column: Table 2 title + 12 tabular rows (each creating an internal gap at x=190..240)
    push(
        42.,
        260.,
        755.,
        10.,
        true,
        "Table 2 Limits for Passenger Automobiles",
    );
    push(
        42.,
        250.,
        742.,
        10.,
        true,
        "Acquired After September 27, 2017",
    );
    for i in 0..12 {
        let y = 710. - i as f32 * 14.;
        push(
            46.,
            112.,
            y,
            9.,
            false,
            &format!("Jan. 1-Dec. 31, {}", 2014 + i),
        );
        push(175., 190., y, 9., false, "3");
        push(242., 272., y, 9., false, &format!("${},600", 8 + i));
    }
    push(
        46.,
        278.,
        530.,
        8.5,
        false,
        "* If you take the special depreciation allowance",
    );
    push(
        46.,
        282.,
        519.,
        8.5,
        false,
        "placed in service in 2025, the limit is $20,200.",
    );
    push(
        42.,
        258.,
        498.,
        10.,
        true,
        "Table 3 Limits for Earlier Automobiles",
    );
    for i in 0..5 {
        let y = 478. - i as f32 * 14.;
        push(46., 112., y, 9., false, &format!("Prior Period {i}"));
        push(175., 190., y, 9., false, "4");
        push(242., 272., y, 9., false, "$1,875");
    }

    // Right column: Table 4 + Column (i) prose + bullet list
    push(
        315.,
        545.,
        755.,
        10.,
        true,
        "Table 4 Limits for Trucks and Vans",
    );
    for i in 0..6 {
        let y = 710. - i as f32 * 14.;
        push(318., 385., y, 9., false, &format!("Truck Row {i}"));
        push(450., 465., y, 9., false, "4");
        push(510., 542., y, 9., false, "$1,975");
    }
    push(
        315.,
        555.,
        605.,
        9.,
        false,
        "Column (i) Elected section 179 cost.",
    );
    push(
        315.,
        558.,
        592.,
        9.,
        false,
        "You cannot elect to expense more than $31,300 of the",
    );
    push(
        315.,
        552.,
        579.,
        9.,
        false,
        "cost of any SUVs placed in service during the year.",
    );
    push(
        315.,
        550.,
        566.,
        9.,
        false,
        "However, the $31,300 limit does not apply to:",
    );
    // Oversized bullet glyph (12 pt) beside 9 pt body text (IRS Antenna House pattern)
    push(316., 321., 530., 12., false, "•");
    push(
        325.,
        545.,
        530.,
        9.,
        false,
        "Designed to seat more than nine persons behind the",
    );
    push(315., 375., 519., 9., false, "driver's seat;");
    push(316., 321., 504., 12., false, "•");
    push(
        325.,
        555.,
        504.,
        9.,
        false,
        "Equipped with a cargo area of at least 6 feet",
    );
    push(315., 395., 493., 9., false, "in interior length.");
    // Genuine bold larger section heading (inverse control for bullet-heading suppression)
    push(315., 395., 460., 12., true, "Section B");
    push(
        315.,
        552.,
        446.,
        9.,
        false,
        "Complete lines 30 through 36 for each vehicle.",
    );

    let (md, _) = format_lines(
        layout_lines(spans, 612.),
        612.,
        true,
        false,
        &HashSet::new(),
        None,
    );
    // Entire left column (Table 2, footnote, Table 3) must precede right column (Table 4, Column (i)).
    let t3_end = md.find("Prior Period 4").unwrap();
    let t4_start = md.find("Table 4 Limits").unwrap();
    let footnote = md.find("the limit is $20,200.").unwrap();
    let bullet1 = md.find("• Designed to seat").unwrap();
    assert!(
        footnote < t3_end && t3_end < t4_start && t4_start < bullet1,
        "left column must finish before right column starts:\n{md}"
    );
    // Oversized bullet glyphs must never promote list items to Markdown headings.
    assert!(
        !md.contains("# • Designed") && !md.contains("# • Equipped"),
        "bullet list items must not become headings:\n{md}"
    );
    // Inverse control: real larger bold section heading still renders as a heading.
    assert!(
        md.contains("### Section B") || md.contains("## Section B"),
        "real section heading must remain a heading:\n{md}"
    );
}

#[test]
fn annotation_and_form_string_cap_sets_unresolved_only_when_exceeded() {
    let annot_pdf = |contents_len: usize| {
        let mut s = "a".repeat(contents_len.saturating_sub(8));
        s.push_str("SENTINEL");
        s.truncate(contents_len);
        let objects = [
            CATALOG.into(),
            PAGES_1.into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [4 0 R] >>".to_string(),
            format!("<< /Type /Annot /Subtype /Text /Contents ({s}) >>"),
        ];
        build_pdf(&objects)
    };
    let exact = annot_pdf(16 * 1024).extract_document_extras(1);
    assert!(!exact.has_unresolved_annotations);
    let over = annot_pdf(16 * 1024 + 1).extract_document_extras(1);
    assert!(over.has_unresolved_annotations);

    let form_pdf = |value_len: usize| {
        let v = "x".repeat(value_len);
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_string(),
            PAGES_1.into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
            format!("<< /FT /Tx /T (Note) /V ({v}) >>"),
        ];
        build_pdf(&objects)
    };
    assert!(
        !form_pdf(16 * 1024)
            .extract_document_extras(1)
            .has_unresolved_annotations
    );
    assert!(
        form_pdf(16 * 1024 + 1)
            .extract_document_extras(1)
            .has_unresolved_annotations
    );
}

#[test]
fn unmapped_multi_byte_glyph_sets_page_incomplete_while_retaining_mapped_text() {
    let cmap = "1 begincodespacerange <0000> <FFFF> endcodespacerange 1 beginbfchar <0041> <0041> endbfchar\n";
    let font = "<< /Type /Font /Subtype /Type0 /BaseFont /T /Encoding /Identity-H /ToUnicode 5 0 R /DescendantFonts [<< /Subtype /CIDFontType2 /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>] >>";
    let make = |hex: &str| {
        let pdf = single_pdf(
            &format!("/F1 {font}"),
            &format!("BT /F1 12 Tf 72 720 Td <{hex}> Tj ET\n"),
            vec![stream_object(cmap)],
        );
        pdf.extract_page_checked(0, false).unwrap()
    };
    let (clean_text, _, _, clean_incomplete) = make("0041");
    assert_eq!(clean_text.trim(), "A");
    assert!(!clean_incomplete);

    let (mixed_text, _, _, mixed_incomplete) = make("00410042");
    assert_eq!(mixed_text.trim(), "A");
    assert!(mixed_incomplete);

    // Type0 CID fallback via encoding CMap + Adobe UCS2 CMap without /ToUnicode.
    let cid_pdf = single_pdf(
        "/F1 << /Type /Font /Subtype /Type0 /BaseFont /T /Encoding /90ms-RKSJ-H /DescendantFonts [<< /Subtype /CIDFontType0 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> >>] >>",
        "BT /F1 12 Tf 72 720 Td <41FFFF> Tj ET\n",
        vec![],
    );
    let (_, _, _, cid_incomplete) = cid_pdf.extract_page_checked(0, false).unwrap();
    assert!(cid_incomplete);
}

#[test]
fn failed_form_xobject_decode_marks_page_incomplete_and_keeps_outer_text() {
    let make = |form_obj: &str| {
        let objects = [
            CATALOG.into(),
            PAGES_1.into(),
            page_obj("<< /Font << /F1 5 0 R >> /XObject << /Form 6 0 R >> >>", 4),
            stream_object("BT /F1 12 Tf 72 720 Td (Outer) Tj ET /Form Do\n"),
            HELV.into(),
            form_obj.to_string(),
        ];
        build_pdf(&objects)
    };
    let ok_stream = "BT /F1 12 Tf 72 700 Td (Inner) Tj ET\n";
    let ok_pdf = make(&format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n{ok_stream}endstream",
        ok_stream.len()
    ));
    let (ok_text, _, _, ok_incomplete) = ok_pdf.extract_page_checked(0, false).unwrap();
    assert!(
        ok_text.contains("Outer") && ok_text.contains("Inner"),
        "{ok_text}"
    );
    assert!(!ok_incomplete);

    let bad_pdf = make(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] /Filter /ASCIIHexDecode /Length 4 >>\nstream\nZZZZ\nendstream",
    );
    let bad_form = bad_pdf.pdf.pages()[0]
        .resources()
        .get_x_object(&Name::new_unescaped(b"Form"))
        .unwrap();
    assert!(bad_form.decoded().is_err());
    let (bad_text, _, _, bad_incomplete) = bad_pdf.extract_page_checked(0, false).unwrap();
    assert!(bad_text.contains("Outer"), "{bad_text}");
    assert!(bad_incomplete);
}

#[test]
fn inline_image_inside_form_xobject_is_detected() {
    let make = |form_body: &str| {
        let objects = [
            CATALOG.into(),
            PAGES_1.into(),
            page_obj("<< /Font << /F1 5 0 R >> /XObject << /Form 6 0 R >> >>", 4),
            stream_object("/Form Do\n"),
            HELV.into(),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n{form_body}endstream",
                form_body.len()
            ),
        ];
        build_pdf(&objects)
    };
    let text_only = make("BT /F1 12 Tf 10 10 Td (Text) Tj ET\n");
    assert!(!text_only.page_has_images(0));

    let with_inline_image = make("BI /W 1 /H 1 /CS /G /BPC 8 ID x EI\n");
    assert!(with_inline_image.page_has_images(0));
}

#[test]
fn table_1688_raised_footnote_markers_bind_without_pulling_subheaders() {
    // Full Table 1688 geometry: both `IOVDD` + raised `a` and `(RP2350 only)` + raised `a`
    // (raised 0.55 em, above the 0.45 em line-band threshold) stay bound to their baseline tokens,
    // plus out-of-order raised footnote `c` on `ADC_AVDD`, while the bottom footnote definition
    // `a` stays separate at the left margin.
    // Construct explicit spans directly for deterministic geometry covering both in-order
    // (IOVDD + a, (RP2350 only) + a) and out-of-order (ADC_AVDD + c emitted after row cells),
    // while the bottom footnote definition `a` stays separate at the left margin.
    let spans = vec![
        Span {
            x0: 60.0,
            x1: 120.0,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Power Supply".into(),
        },
        Span {
            x0: 180.0,
            x1: 220.0,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Supplies".into(),
        },
        Span {
            x0: 60.0,
            x1: 88.0,
            y: 680.0,
            font_size: 9.0,
            is_bold: false,
            text: "IOVDD".into(),
        },
        Span {
            x0: 88.5,
            x1: 92.0,
            y: 685.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
        Span {
            x0: 180.0,
            x1: 225.0,
            y: 680.0,
            font_size: 9.0,
            is_bold: false,
            text: "Digital IO".into(),
        },
        Span {
            x0: 60.0,
            x1: 112.0,
            y: 660.0,
            font_size: 9.0,
            is_bold: false,
            text: "QSPI_IOVDD".into(),
        },
        Span {
            x0: 180.0,
            x1: 225.0,
            y: 660.0,
            font_size: 9.0,
            is_bold: false,
            text: "Digital IO".into(),
        },
        Span {
            x0: 60.0,
            x1: 114.0,
            y: 648.0,
            font_size: 9.0,
            is_bold: false,
            text: "(RP2350 only)".into(),
        },
        Span {
            x0: 114.5,
            x1: 118.0,
            y: 653.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
        Span {
            x0: 60.0,
            x1: 108.0,
            y: 628.0,
            font_size: 9.0,
            is_bold: false,
            text: "ADC_AVDD".into(),
        },
        Span {
            x0: 180.0,
            x1: 202.0,
            y: 628.0,
            font_size: 9.0,
            is_bold: false,
            text: "ADC".into(),
        },
        Span {
            x0: 108.5,
            x1: 112.0,
            y: 633.0,
            font_size: 6.0,
            is_bold: false,
            text: "c".into(),
        },
        // Footnote definition line at bottom left: `a` precedes text on the left, never binds upward.
        Span {
            x0: 54.0,
            x1: 58.0,
            y: 565.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
        Span {
            x0: 60.0,
            x1: 200.0,
            y: 560.0,
            font_size: 9.0,
            is_bold: false,
            text: "If IOVDD < 2.5V, adjust registers.".into(),
        },
    ];
    let (text, _) = format_lines(
        layout_lines(spans, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(text.contains("IOVDDa"), "{text}");
    assert!(text.contains("(RP2350 only)a"), "{text}");
    assert!(text.contains("ADC_AVDDc"), "{text}");
    assert!(!text.contains("\na\nIOVDD"), "{text}");
    assert!(!text.contains("\na\n(RP2350 only)"), "{text}");
    assert!(!text.contains("\nc\nADC_AVDD"), "{text}");
    assert!(text.contains("a\nIf IOVDD < 2.5V"), "{text}");

    // Inverse guards:
    // 1. Small-font column subheaders / centered captions above a row never pull downward.
    // 2. Small-font uppercase labels ("ID") or multi-char words ("min") never bind.
    // 3. Raised mathematical exponents (`10^6`, `2^-1`) and `10x` keep exact output.
    // 4. Out-of-order raised footnote marker inside a code fence stays untouched.
    let guard_spans = vec![
        Span {
            x0: 60.0,
            x1: 90.0,
            y: 711.0,
            font_size: 6.5,
            is_bold: false,
            text: "min".into(),
        },
        Span {
            x0: 60.0,
            x1: 90.0,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Limit".into(),
        },
        Span {
            x0: 140.0,
            x1: 150.0,
            y: 710.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
        Span {
            x0: 130.0,
            x1: 160.0,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Value".into(),
        },
        Span {
            x0: 210.0,
            x1: 218.0,
            y: 705.0,
            font_size: 6.0,
            is_bold: false,
            text: "ID".into(),
        },
        Span {
            x0: 180.0,
            x1: 209.5,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Code".into(),
        },
        // Small-font paired phrase right above baseline must not tear off its first token.
        Span {
            x0: 280.0,
            x1: 284.0,
            y: 705.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
        Span {
            x0: 288.0,
            x1: 294.0,
            y: 705.0,
            font_size: 6.0,
            is_bold: false,
            text: "b".into(),
        },
        Span {
            x0: 250.0,
            x1: 279.5,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "Pair".into(),
        },
    ];
    let (guard_text, _) = format_lines(
        layout_lines(guard_spans, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(!guard_text.contains("Limitmin"), "{guard_text}");
    assert!(!guard_text.contains("Valuea"), "{guard_text}");
    assert!(!guard_text.contains("CodeID"), "{guard_text}");
    assert!(!guard_text.contains("Paira"), "{guard_text}");

    let math = ptext(
        "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (6) Tj 0 Ts /F1 10 Tf ( and 2) Tj /F1 7 Tf 4 Ts (-1) Tj 0 Ts /F1 10 Tf ( and 10) Tj /F1 7 Tf 4 Ts (x) Tj ET\n",
        true,
    );
    assert_eq!(math, "10^6 and 2^-1 and 10x");

    let fenced_ooo = vec![
        Span {
            x0: 60.0,
            x1: 80.0,
            y: 720.0,
            font_size: 9.0,
            is_bold: false,
            text: "```".into(),
        },
        Span {
            x0: 60.0,
            x1: 90.0,
            y: 700.0,
            font_size: 9.0,
            is_bold: false,
            text: "IOVDD".into(),
        },
        Span {
            x0: 60.0,
            x1: 80.0,
            y: 680.0,
            font_size: 9.0,
            is_bold: false,
            text: "```".into(),
        },
        Span {
            x0: 90.5,
            x1: 94.0,
            y: 705.0,
            font_size: 6.0,
            is_bold: false,
            text: "a".into(),
        },
    ];
    let (fenced_text, _) = format_lines(
        layout_lines(fenced_ooo, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(!fenced_text.contains("IOVDDa"), "{fenced_text}");
}

#[test]
fn wrapped_table_row_labels_merge_into_col0_with_guards() {
    let sp = |x0: f32, x1: f32, y: f32, font_size: f32, is_bold: bool, text: &str| Span {
        x0,
        x1,
        y,
        font_size,
        is_bold,
        text: text.into(),
    };
    // Full 6-column RP2350 Table 1688 geometry with wrapped qualifiers on both a
    // middle row and the last row before the page footer.
    let cols = [
        (54.0, 118.0),
        (160.0, 212.0),
        (250.0, 275.0),
        (315.0, 360.0),
        (405.0, 430.0),
        (475.0, 505.0),
    ];
    let mut spans = Vec::new();
    let push_row = |out: &mut Vec<Span>, y: f32, bold: bool, vals: [&str; 6]| {
        for ((x0, x1), v) in cols.iter().zip(vals) {
            out.push(sp(*x0, *x1, y, 9.0, bold, v));
        }
    };
    push_row(
        &mut spans,
        700.0,
        true,
        ["Power Supply", "Supplies", "Min", "Typ", "Max", "Units"],
    );
    push_row(
        &mut spans,
        680.0,
        false,
        ["IOVDD", "Digital IO", "1.62", "1.8 / 3.3", "3.63", "V"],
    );
    spans.push(sp(82.5, 86.0, 685.0, 6.0, false, "a"));
    // Adjust IOVDD x1 so raised `a` is adjacent.
    let len = spans.len();
    spans[len - 7].x1 = 82.0;
    push_row(
        &mut spans,
        660.0,
        false,
        ["QSPI_IOVDD", "Digital IO", "1.62", "1.8 / 3.3", "3.63", "V"],
    );
    spans.push(sp(54.0, 108.0, 648.0, 9.0, false, "(RP2350 only)"));
    spans.push(sp(108.5, 112.0, 653.0, 6.0, false, "a"));
    push_row(
        &mut spans,
        628.0,
        false,
        ["QSPI_IOVDD", "Digital IO", "2.97", "3.3", "3.63", "V"],
    );
    spans.push(sp(54.0, 108.0, 616.0, 9.0, false, "(RP2354 only)"));
    // Footer far below last row.
    spans.push(sp(
        54.0,
        190.0,
        520.0,
        9.0,
        false,
        "Electrical and mechanical",
    ));
    spans.push(sp(475.0, 495.0, 520.0, 9.0, false, "1340"));
    let (md, _) = format_lines(
        layout_lines(spans, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(
        md.contains("Power Supply\tSupplies\tMin\tTyp\tMax\tUnits"),
        "{md}"
    );
    assert!(
        md.contains("IOVDDa\tDigital IO\t1.62\t1.8 / 3.3\t3.63\tV"),
        "{md}"
    );
    assert!(
        md.contains("QSPI_IOVDD (RP2350 only)a\tDigital IO\t1.62\t1.8 / 3.3\t3.63\tV"),
        "{md}"
    );
    assert!(
        md.contains("QSPI_IOVDD (RP2354 only)\tDigital IO\t2.97\t3.3\t3.63\tV"),
        "{md}"
    );

    // Multi-line wrapped row label (2 continuation lines).
    let mut multi = Vec::new();
    push_row(
        &mut multi,
        700.0,
        false,
        ["Supply", "Target", "Min", "Typ", "Max", "Units"],
    );
    push_row(
        &mut multi,
        680.0,
        false,
        ["DVDD", "Core", "1.05", "1.1", "1.16", "V"],
    );
    push_row(
        &mut multi,
        660.0,
        false,
        ["QSPI_IOVDD", "Digital IO", "1.62", "1.8", "3.63", "V"],
    );
    multi.push(sp(54.0, 108.0, 649.0, 9.0, false, "(RP2350"));
    multi.push(sp(54.0, 92.0, 638.0, 9.0, false, "only)"));
    push_row(
        &mut multi,
        620.0,
        false,
        ["ADC_AVDD", "ADC", "1.62", "3.3", "3.63", "V"],
    );
    let (multi_md, _) = format_lines(
        layout_lines(multi, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(
        multi_md.contains("QSPI_IOVDD (RP2350 only)\tDigital IO\t1.62\t1.8\t3.63\tV"),
        "{multi_md}"
    );

    // Inverse guards: col-1 continuation, evenly spaced divider row, bold/non-bold
    // mismatch after header, footnote/Note prefix below last row, and fenced code.
    let mut guards = Vec::new();
    push_row(
        &mut guards,
        700.0,
        true,
        ["Rail", "Desc", "Min", "Typ", "Max", "Units"],
    );
    guards.push(sp(54.0, 90.0, 688.0, 9.0, false, "General"));
    push_row(
        &mut guards,
        668.0,
        false,
        ["RailA", "Desc A", "1.0", "1.1", "1.2", "V"],
    );
    // Evenly spaced (12pt above, 12pt below) divider row must not merge into RailA.
    guards.push(sp(54.0, 90.0, 656.0, 9.0, false, "Analog"));
    push_row(
        &mut guards,
        644.0,
        false,
        ["RailB", "Desc B", "2.0", "2.1", "2.2", "V"],
    );
    // Continuation under column 1 (x0 = 160), not column 0.
    guards.push(sp(160.0, 200.0, 632.0, 9.0, false, "extra"));
    push_row(
        &mut guards,
        612.0,
        false,
        ["RailC", "Desc C", "3.0", "3.1", "3.2", "V"],
    );
    guards.push(sp(54.0, 95.0, 600.0, 9.0, false, "Note: min"));
    guards.push(sp(54.0, 100.0, 560.0, 9.0, false, "```"));
    push_row(
        &mut guards,
        548.0,
        false,
        ["C0", "C1", "C2", "C3", "C4", "C5"],
    );
    push_row(
        &mut guards,
        536.0,
        false,
        ["D0", "D1", "D2", "D3", "D4", "D5"],
    );
    push_row(
        &mut guards,
        524.0,
        false,
        ["E0", "E1", "E2", "E3", "E4", "E5"],
    );
    guards.push(sp(54.0, 80.0, 512.0, 9.0, false, "tail"));
    guards.push(sp(54.0, 100.0, 490.0, 9.0, false, "```"));
    let (guard_md, _) = format_lines(
        layout_lines(guards, 612.0),
        612.0,
        true,
        false,
        &HashSet::new(),
        None,
    );
    assert!(!guard_md.contains("Rail General"), "{guard_md}");
    assert!(!guard_md.contains("RailA Analog"), "{guard_md}");
    assert!(!guard_md.contains("RailB extra"), "{guard_md}");
    assert!(!guard_md.contains("RailC Note: min"), "{guard_md}");
    assert!(!guard_md.contains("E0 tail"), "{guard_md}");
}

#[test]
fn mathematical_letter_exponents_preserve_footnotes_and_10x() {
    for (stream, expected) in [
        // Positive mathematical letter exponents
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (n) Tj ET\n",
            "2^n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (up to 2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf ( values) Tj ET\n",
            "up to 2^n values",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (O\\(2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf (\\)) Tj ET\n",
            "O(2^n)",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (n) Tj ET\n",
            "10^n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (-n) Tj ET\n",
            "2^-n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (-) Tj (n) Tj ET\n",
            "2^-n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (n-1) Tj ET\n",
            "2^n-1",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (2k) Tj ET\n",
            "2^2k",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (k) Tj 0 Ts /F1 10 Tf ( - 1) Tj ET\n",
            "2^k - 1",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (e) Tj /F1 7 Tf 4 Ts (x) Tj ET\n",
            "e^x",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (e) Tj /F1 7 Tf 4 Ts (-x) Tj ET\n",
            "e^-x",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( = 100) Tj ET\n",
            "10^x = 100",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (y = 10) Tj /F1 7 Tf 4 Ts (x) Tj ET\n",
            "y = 10^x",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (\\(10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf (\\)) Tj ET\n",
            "(10^x)",
        ),
        // Inverse guards: literal 10x, footnotes, document labels, non-raised, fenced
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (x) Tj ET\n",
            "10x",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( faster) Tj ET\n",
            "10x faster",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (\\(10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( faster\\)) Tj ET\n",
            "(10x faster)",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf (-bit) Tj ET\n",
            "10x-bit",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts (a) Tj ET\n",
            "2a",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (10) Tj /F1 7 Tf 4 Ts (a) Tj ET\n",
            "10a",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (Table 12) Tj /F1 7 Tf 4 Ts (n) Tj ET\n",
            "Table 12n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (Figure 2) Tj /F1 7 Tf 4 Ts (n) Tj ET\n",
            "Figure 2n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (Version 2) Tj /F1 7 Tf 4 Ts (n) Tj ET\n",
            "Version 2n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (Section 10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( = 1) Tj ET\n",
            "Section 10x = 1",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 10 Tf 4 Ts (n) Tj ET\n",
            "2n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 0 Ts (n) Tj ET\n",
            "2n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (2) Tj /F1 7 Tf 4 Ts [-858 (n)] TJ ET\n",
            "2 n",
        ),
        (
            "BT /F1 10 Tf 60 700 Td (```) Tj 0 -12 Td (2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf 0 -12 Td (```) Tj ET\n",
            "```\n2n\n\n```",
        ),
    ] {
        assert_eq!(ptext(stream, true), expected, "{stream}");
    }

    // Unicode superscript U+207F stays preserved rather than flattened to `2n`.
    let content = "BT /F1 10 Tf 60 700 Td (2A) Tj ET\n";
    let cmap = "begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfchar\n<41> <207F>\nendbfchar\nendcmap\n";
    let pdf = single_pdf(
        "/F1 5 0 R",
        content,
        vec![
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 6 0 R >>".into(),
            stream_object(cmap),
        ],
    );
    assert_eq!(pdf.extract_page(0, true).unwrap().0, "2ⁿ");
}

#[test]
fn type0_word_spacing_tw_follows_iso_32000_single_byte_rule() {
    // ISO 32000-1 §9.3.3: Tw applies strictly to single-byte character code 0x20.
    assert!(hayro_cmap::CMap::identity_h()
        .lookup_cid_code(0x20, 1)
        .is_none());

    let cmap = concat!(
        "/CIDInit /ProcSet findresource begin\n",
        "12 dict begin\n",
        "begincmap\n",
        "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n",
        "/CMapName /Adobe-Identity-UCS def\n",
        "/CMapType 2 def\n",
        "1 begincodespacerange\n",
        "<0000> <FFFF>\n",
        "endcodespacerange\n",
        "6 beginbfchar\n",
        "<0003> <0020>\n",
        "<0008> <0025>\n",
        "<0010> <002D>\n",
        "<0011> <002E>\n",
        "<0020> <0020>\n",
        "<00B7> <2019>\n",
        "endbfchar\n",
        "3 beginbfrange\n",
        "<0013> <001C> <0030>\n",
        "<0024> <003D> <0041>\n",
        "<0044> <005D> <0061>\n",
        "endbfrange\n",
        "endcmap\n",
        "CMapName currentdict /CMap defineresource pop\n",
        "end\n",
        "end\n",
    );
    let widths = concat!(
        "[3 [274] 8 [818] 16 [400] 17 [217] 19 28 539 32 [274] ",
        "36 [645] 37 [573] 42 [686] 44 [266] 54 [531] 55 [524] 57 [621] ",
        "68 [509] 69 [588] 70 [462] 71 [589] 72 [523] 73 [313] 74 [589] 75 [566] ",
        "76 77 242 79 [242] 81 [566] 82 [586] 83 [588] 85 [348] 86 [424] 87 [339] ",
        "88 [566] 89 [479] 90 [723] 92 [484] 183 [229]]",
    );
    let cid_hex = |s: &str| -> String {
        let mut out = String::from("<");
        for c in s.chars() {
            let code: u16 = match c {
                ' ' => 0x0003,
                '%' => 0x0008,
                '-' => 0x0010,
                '.' => 0x0011,
                '’' => 0x00B7,
                '0'..='9' => 0x0013 + (c as u16 - b'0' as u16),
                'A'..='Z' => 0x0024 + (c as u16 - b'A' as u16),
                'a'..='z' => 0x0044 + (c as u16 - b'a' as u16),
                other => panic!("unmapped test char {other:?}"),
            };
            out.push_str(&format!("{code:04X}"));
        }
        out.push('>');
        out
    };
    let tj_with_space_adj = |s: &str, adj: &str| -> String {
        let mut out = String::from("[");
        for c in s.chars() {
            out.push_str(&cid_hex(&c.to_string()));
            if c == ' ' {
                out.push(' ');
                out.push_str(adj);
                out.push(' ');
            }
        }
        out.push(']');
        out
    };
    let w_em = |c: char| -> f32 {
        let w = match c {
            ' ' => 274.0,
            '%' => 818.0,
            '-' => 400.0,
            '.' => 217.0,
            '’' => 229.0,
            '0'..='9' => 539.0,
            'A' => 645.0,
            'B' => 573.0,
            'G' => 686.0,
            'I' => 266.0,
            'S' => 531.0,
            'T' => 524.0,
            'V' => 621.0,
            'a' => 509.0,
            'b' => 588.0,
            'c' => 462.0,
            'd' => 589.0,
            'e' => 523.0,
            'f' => 313.0,
            'g' => 589.0,
            'h' => 566.0,
            'i' | 'j' | 'l' => 242.0,
            'n' => 566.0,
            'o' => 586.0,
            'p' => 588.0,
            'r' => 348.0,
            's' => 424.0,
            't' => 339.0,
            'u' => 566.0,
            'v' => 479.0,
            'w' => 723.0,
            'y' => 484.0,
            other => panic!("missing width for {other:?}"),
        };
        w / 1000.0
    };

    // 1. Negative Tw paired with positive TJ on Type0 <0003> must NOT collapse spaces.
    let line1 = tj_with_space_adj("1.06 scaling factor that applies to the", "64");
    // 2. Positive Tw paired with negative TJ + Td before "-" must NOT reorder "G-SIB’s".
    let prefix = "The leverage ratio buffer will be set at 50% of a G";
    let line2 = tj_with_space_adj(prefix, "-103");
    let mut td_hyphen = 0.0f32;
    for c in prefix.chars() {
        td_hyphen += w_em(c) - 0.003;
        if c == ' ' {
            td_hyphen += 0.103;
        }
    }
    td_hyphen += 0.0034; // Matches BIS p. 145 gap between G and '-'

    // 3. Two-byte <0020> (low byte == 0x20) must also ignore Tw.
    let line3_prefix = "of a ";
    let line3_td = line3_prefix.chars().map(w_em).sum::<f32>() + w_em('G');
    let line3 = format!(
        "0 Tc 0.8 Tw 9.96 0 0 9.96 60 620 Tm [{}<0020>{}] TJ {line3_td:.4} 0 Td <0010> Tj 0.400 0 Td {} Tj",
        cid_hex("of a"),
        cid_hex("G"),
        cid_hex("SIB")
    );

    // 4. Inverse guards: kerning pairs AV/To in Type0 and Type1 must NOT gain spaces.
    let content = format!(
        "BT /F1 1 Tf -0.001 Tc -0.064 Tw 8.04 0 0 8.04 59.4 720 Tm {line1} TJ ET\n\
         BT /F1 1 Tf -0.003 Tc 0.103 Tw 9.96 0 0 9.96 76.56 680 Tm {line2} TJ 0 Tc 0 Tw {td_hyphen:.4} 0 Td <0010> Tj 0.398 0 Td {} Tj ET\n\
         BT /F1 1 Tf {line3} ET\n\
         BT /F1 1 Tf 0 Tc 0.25 Tw 10 0 0 10 60 580 Tm [<0024> 80 <0039> -300 <0037> 80 <0052>] TJ ET\n\
         BT /F2 10 Tf 0 Tc 0 Tw 60 560 Td [(A) 80 (V) -300 (T) 80 (o)] TJ ET\n",
        cid_hex("SIB’s"),
    );
    let pdf = single_pdf(
        "/F1 5 0 R /F2 8 0 R",
        &content,
        vec![
            "<< /Type /Font /Subtype /Type0 /BaseFont /TestSegoe /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>".into(),
            format!(
                "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /TestSegoe /DW 1000 /W {widths} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>"
            ),
            stream_object(cmap),
            HELV.into(),
        ],
    );
    let (text, _) = pdf.extract_page(0, false).expect("extract Type0 Tw page");
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines[0], "1.06 scaling factor that applies to the",
        "{text}"
    );
    assert_eq!(
        lines[1], "The leverage ratio buffer will be set at 50% of a G-SIB’s",
        "{text}"
    );
    assert_eq!(lines[2], "of a G-SIB", "{text}");
    assert_eq!(lines[3], "AV To", "{text}");
    assert_eq!(lines[4], "AV To", "{text}");

    // 5. Simple font Tw: applies to single-byte 0x20, NOT to 0xA0 mapped to ' '.
    let simple_cmap = concat!(
        "begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
        "1 beginbfchar\n<A0> <0020>\nendbfchar\nendcmap\n",
    );
    let simple_content = concat!(
        "BT /F1 10 Tf 10 Tw 60 720 Td (a ) Tj (b) Tj 0 Tw 11 0 Td (X) Tj ET\n",
        "BT /F1 10 Tf 10 Tw 60 700 Td (a\\240) Tj (b) Tj 0 Tw 11 0 Td (X) Tj ET\n",
    );
    let mut simple_widths = vec![500u16; 129]; // codes 32..=160
    simple_widths[0] = 278; // 0x20
    simple_widths[160 - 32] = 278; // 0xA0
    let simple_widths_str = simple_widths
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let simple_pdf = single_pdf(
        "/F1 5 0 R",
        simple_content,
        vec![
            format!(
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 32 /LastChar 160 /Widths [{simple_widths_str}] /ToUnicode 6 0 R >>"
            ),
            stream_object(simple_cmap),
        ],
    );
    let (simple_text, _) = simple_pdf
        .extract_page(0, false)
        .expect("extract simple Tw page");
    let simple_lines: Vec<&str> = simple_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    // Single-byte 0x20 gets +10pt Tw so `b` moves past `X` (11pt); 0xA0 does not.
    assert_eq!(simple_lines[0], "a Xb", "{simple_text}");
    assert_eq!(simple_lines[1], "a bX", "{simple_text}");
}

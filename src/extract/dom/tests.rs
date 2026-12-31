use super::*;

#[cfg(test)]
mod meta_refresh_tests {
    use super::*;

    #[test]
    fn meta_refresh_parses_redirect_stub_and_ignores_content_pages() {
        let base = Url::parse("https://www.inkandswitch.com/local-first/").unwrap();
        let stub = ParsedHtml::parse(
            r#"<!doctype html><html><head><meta http-equiv="refresh" content="0; url=/essay/local-first"></head></html>"#,
        );
        assert_eq!(
            stub.meta_refresh_url(&base).as_ref().map(Url::as_str),
            Some("https://www.inkandswitch.com/essay/local-first")
        );

        let quoted = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="Refresh" content="2; URL='https://example.org/next'"></head></html>"#,
        );
        assert_eq!(
            quoted.meta_refresh_url(&base).as_ref().map(Url::as_str),
            Some("https://example.org/next")
        );

        let slow = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="refresh" content="30; url=/reload"></head></html>"#,
        );
        assert!(slow.meta_refresh_url(&base).is_none());

        let js_scheme = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="refresh" content="0; url=javascript:alert(1)"></head></html>"#,
        );
        assert!(js_scheme.meta_refresh_url(&base).is_none());

        let full_body = format!(
            r#"<html><head><meta http-equiv="refresh" content="0; url=/other"></head><body><p>{}</p></body></html>"#,
            "substantial article content ".repeat(12)
        );
        assert!(ParsedHtml::parse(&full_body)
            .meta_refresh_url(&base)
            .is_none());

        // Pre-parse fast check skips normal HTML without meta-refresh tokens.
        assert!(!may_contain_meta_refresh(
            "<html><head><title>Normal</title></head><body><p>Refresh your view</p></body></html>"
        ));
        assert!(may_contain_meta_refresh(
            r#"<html><head><meta HTTP-EQUIV="Refresh" content="0; url=/next"></head></html>"#
        ));

        // SSRF & HTTPS->HTTP downgrade targets are blocked from a public HTTPS origin.
        for blocked in [
            "http://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/admin",
            "https://localhost:8080/internal",
            "http://example.org/downgrade",
        ] {
            let html = format!(
                r#"<html><head><meta http-equiv="refresh" content="0; url={blocked}"></head></html>"#
            );
            assert!(
                ParsedHtml::parse(&html).meta_refresh_url(&base).is_none(),
                "meta-refresh SSRF/downgrade target must be blocked: {blocked}"
            );
        }
    }

    #[test]
    fn visible_login_form_metrics_respect_visibility_containers_and_form_scope() {
        // Positive cases: visible <form> with visible password input + visible login submit control.
        for html in [
            r#"<main><form><input type="password" name="pw"><button type="submit">Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button><span>Sign</span> <span>In</span> to App</button></form></main>"#,
            r#"<main><form><input type="password"><input type="submit" value="Login"></form></main>"#,
            r#"<main><form><input type="password"><input type="button" value="Authenticate with SSO"></form></main>"#,
            r#"<main><form><input type="password"><button type="button">Log<br>in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                m.has_visible_login_form,
                "expected has_visible_login_form: {html}"
            );
        }

        // Excluded containers and hidden modals keep has_password_input=true while has_visible_login_form=false.
        for html in [
            r#"<div hidden><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div style="display:none"><form><input type="password"><button>Sign in</button></form></div>"#,
            r#"<div aria-hidden="true"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div class="d-none"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<dialog open><form><input type="password"><button>Sign in</button></form></dialog>"#,
            r#"<dialog><form><input type="password"><button>Sign in</button></form></dialog>"#,
            r#"<div role="dialog"><form><input type="password"><button>Sign in</button></form></div>"#,
            r#"<header><form><input type="password"><button>Log in</button></form></header>"#,
            r#"<nav><form><input type="password"><button>Log in</button></form></nav>"#,
            r#"<aside><form><input type="password"><button>Log in</button></form></aside>"#,
            r#"<div role="navigation"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div role="search"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div role="banner"><form><input type="password"><button>Log in</button></form></div>"#,
            // Hidden password input or hidden submit button inside visible form.
            r#"<main><form><input type="password" hidden><button>Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button hidden>Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button><span class="sr-only">Log in</span>Continue</button></form></main>"#,
            // Password input and login button split across two separate forms.
            r#"<main><form><input type="password"></form><form><button>Log in</button></form></main>"#,
            // Non-login button labels and word-boundary false positives.
            r#"<main><form><input type="password"><button>Sign up</button></form></main>"#,
            r#"<main><form><input type="password"><button>Blog in progress</button></form></main>"#,
            r#"<main><form><input type="password"><button>Log into settings</button></form></main>"#,
            r#"<main><form><input type="password"><button>Reauthenticate</button></form></main>"#,
            r#"<main><form><input type="password"><button type="reset">Log in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(
                m.has_password_input,
                "has_password_input must remain untouched: {html}"
            );
            assert!(
                !m.has_visible_login_form,
                "must NOT trigger has_visible_login_form: {html}"
            );
        }

        // Login button without password input.
        let no_pw = ParsedHtml::parse(
            r#"<main><form><input type="text"><button>Log in</button></form></main>"#,
        )
        .text_metrics();
        assert!(!no_pw.has_password_input && !no_pw.has_visible_login_form);
    }

    #[test]
    fn pre_sibling_toolbar_strips_short_control_siblings_and_preserves_code_and_cm_lines() {
        let base = Url::parse("https://docs.example.dev/guide").unwrap();
        let html = r#"<html><body><main>
            <pre>
                <div class="code-header"><span>rust</span><button type="button">Copy</button></div>
                <code class="language-rust">fn direct_sibling() {}</code>
            </pre>
            <pre>
                <div class="wrapper">
                    <div class="toolbar"><span>bash</span><span role="button">Copy</span></div>
                    <code class="language-bash">echo wrapped_sibling</code>
                </div>
            </pre>
            <pre>
                <div class="controls"><label>Wrap</label><input type="checkbox"><select><option>v1</option></select></div>
                <code class="language-sh">ls -la</code>
            </pre>
            <pre>
                <div class="long-note">This explanatory note exceeds thirty-two bytes of prose.<button>Copy</button></div>
                <code class="language-txt">kept_with_note</code>
            </pre>
            <pre>
                <div class="no-control"><span>caption</span></div>
                <code class="language-txt">kept_with_caption</code>
            </pre>
            <pre><code class="language-js"><div class="cm-line"><span role="button">▾</span><span>const cm = 1;</span></div><div class="cm-line"><span>return cm;</span></div></code></pre>
            <pre><div class="cm-line"><button>▾</button><span>bare_pre_cm_line();</span></div></pre>
            <div class="code-block">
                <pre><code class="language-bash">echo external_next_sibling</code></pre>
                <div class="code-toolbar"><button type="button">Copy</button></div>
            </div>
            <div class="code-block">
                <div class="code-header"><span>python</span><button type="button">Copy</button></div>
                <pre><code class="language-python">print("external_prev_sibling")</code></pre>
            </div>
            <div class="code-block">
                <pre><code class="language-sh">echo direct_btn_sibling</code></pre>
                <button type="button">Copy</button>
            </div>
            <section>
                <pre><code class="language-txt">section_code</code></pre>
                <button type="button">SubmitForm</button>
            </section>
            <div class="code-block">
                <pre><code class="language-txt">prose_sibling_code</code></pre>
                <div class="prose-note">This sibling explanation exceeds thirty-two bytes of prose.<button type="button">ActionBtn</button></div>
            </div>
            <div class="cm-editor">
                <div class="cm-gutters"><div class="cm-gutter cm-foldGutter"><span role="button">▾</span></div></div>
                <pre><code class="language-rs"><div class="cm-line"><span>let kept_cm = 2;</span></div></code></pre>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("fn direct_sibling() {}"), "{md}");
        assert!(!md.contains("rust\nfn direct_sibling"), "{md}");
        assert!(md.contains("echo wrapped_sibling"), "{md}");
        assert!(!md.contains("bash\necho wrapped_sibling"), "{md}");
        assert!(md.contains("ls -la"), "{md}");
        assert!(!md.contains("Wrap"), "{md}");
        // > 32 B non-control text sibling keeps its prose while stripping its <button>.
        assert!(
            md.contains("This explanatory note exceeds thirty-two bytes of prose."),
            "{md}"
        );
        assert!(md.contains("kept_with_note"), "{md}");
        // Sibling without interactive control stays intact.
        assert!(md.contains("caption"), "{md}");
        assert!(md.contains("kept_with_caption"), "{md}");
        // CodeMirror `.cm-line` wrappers inside `<code>` and bare `<pre>` stay intact.
        assert!(md.contains("const cm = 1;\nreturn cm;"), "{md}");
        assert!(md.contains("bare_pre_cm_line();"), "{md}");
        // External immediate siblings of `<pre>` inside non-root code wrappers strip Copy buttons
        // while preserving non-empty header caption text (e.g. filenames/language labels).
        assert!(md.contains("echo external_next_sibling"), "{md}");
        assert!(md.contains("print(\"external_prev_sibling\")"), "{md}");
        assert!(md.contains("python"), "{md}");
        assert!(md.contains("echo direct_btn_sibling"), "{md}");
        assert!(!md.contains("Copy"), "{md}");
        // Inverse guards: `<section>` sibling button, > 32 B sibling prose, and CodeMirror editor stay intact.
        assert!(
            md.contains("section_code") && md.contains("SubmitForm"),
            "{md}"
        );
        assert!(
            md.contains("prose_sibling_code")
                && md.contains("This sibling explanation exceeds thirty-two bytes of prose."),
            "{md}"
        );
        assert!(md.contains("let kept_cm = 2;"), "{md}");
    }

    #[test]
    fn repeated_micro_control_pruning_respects_thresholds_exclusions_and_zero_clutter() {
        let base = Url::parse("https://forum.example.org/posts/42?sort=top").unwrap();
        let html = r##"<html><body><main>
            <h1>Thread</h1>
            <h2><a href="#">HeadingAnchor</a> Section</h2>
            <h2><a href="#">HeadingAnchor</a> Section 2</h2>
            <h2><a href="#">HeadingAnchor</a> Section 3</h2>
            <h2><a href="#">HeadingAnchor</a> Section 4</h2>
            <h2><a href="#">HeadingAnchor</a> Section 5</h2>
            <div class="comments">
                <div><p>Comment 1</p><button>Reply</button><button>KeepTwo</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=1">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=1">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 2</p><button>Reply</button><button>KeepTwo</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=2">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=2">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 3</p><button>Reply</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=3">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=3">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 4</p><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=4">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=4">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 5</p><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=5">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=5">Upvote</a></div>
            </div>
            <table>
                <thead><tr><th>Name</th><th>Action</th></tr></thead>
                <tbody>
                    <tr><td>A</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>B</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>C</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>D</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>E</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                </tbody>
            </table>
            <ul>
                <li>Paper 1 <a href="/pdf/2401.0001">[pdf]</a> <a href="../src/a.rs.html">source</a> <a href="#sec-1">Details</a></li>
                <li>Paper 2 <a href="/pdf/2401.0002">[pdf]</a> <a href="../src/b.rs.html">source</a> <a href="#sec-2">Details</a></li>
                <li>Paper 3 <a href="/pdf/2401.0003">[pdf]</a> <a href="../src/c.rs.html">source</a> <a href="#sec-3">Details</a></li>
                <li>Paper 4 <a href="/pdf/2401.0004">[pdf]</a> <a href="../src/d.rs.html">source</a> <a href="#sec-4">Details</a></li>
                <li>Paper 5 <a href="/pdf/2401.0005">[pdf]</a> <a href="../src/e.rs.html">source</a> <a href="#sec-5">Details</a></li>
            </ul>
        </main></body></html>"##;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            doc.warning.is_none(),
            "no warning clutter: {:?}",
            doc.warning
        );
        // Suppressed repeated controls.
        for dropped in ["Reply", "Share", "Bookmark", "Flag", "Upvote"] {
            assert!(
                !doc.content.contains(dropped),
                "should prune {dropped}:\n{}",
                doc.content
            );
        }
        // Thresholds, href-carrying button, and >25 char button preserved.
        assert!(doc.content.contains("KeepTwo"), "{}", doc.content);
        assert!(doc.content.contains("HrefBtn"), "{}", doc.content);
        assert!(
            doc.content
                .contains("Very long button label over twenty five chars"),
            "{}",
            doc.content
        );
        assert!(doc.content.contains("OnlyFour"), "{}", doc.content);
        // Exclusions: headings, tables, and distinct-href `<li>` links preserved.
        assert!(doc.content.contains("HeadingAnchor"), "{}", doc.content);
        assert!(doc.content.contains("TableAct"), "{}", doc.content);
        assert!(doc.content.contains("TblLink"), "{}", doc.content);
        assert_eq!(doc.content.matches("[pdf]").count(), 5, "{}", doc.content);
        assert_eq!(
            doc.content.matches("[source]").count(),
            5,
            "{}",
            doc.content
        );
        assert_eq!(
            doc.content.matches("[Details]").count(),
            5,
            "{}",
            doc.content
        );
    }

    #[test]
    fn discourse_markdown_advertisement_synthesizes_same_origin_raw_and_rejects_invalid() {
        let html = r#"<!doctype html><html><head>
            <meta name="GENERATOR" content="Discourse 3.3.0.beta1 - https://github.com/discourse/discourse">
            <base href="https://cdn.other.example/assets/">
            <title>Topic</title>
        </head><body><main><p>Hello</p></main></body></html>"#;
        let parsed = ParsedHtml::parse(html);

        for (input, expected) in [
            (
                "https://meta.discourse.org/t/12345",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/7",
                "https://meta.discourse.org/raw/12345/7",
            ),
            (
                "https://meta.discourse.org/t/12345/7/",
                "https://meta.discourse.org/raw/12345/7",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345?page=1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9",
                "https://meta.discourse.org/raw/12345/9",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9/",
                "https://meta.discourse.org/raw/12345/9",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9?page=1",
                "https://meta.discourse.org/raw/12345/9",
            ),
        ] {
            let url = Url::parse(input).unwrap();
            assert_eq!(
                parsed
                    .markdown_advertisement(&url, false)
                    .as_ref()
                    .map(Url::as_str),
                Some(expected),
                "input={input}"
            );
        }

        // Non-numeric IDs, extra segments, non-topic paths, paginated pages (>1), post 0, and credentialed URLs must return None.
        for bad in [
            "https://meta.discourse.org/t/not-numeric",
            "https://meta.discourse.org/t/my-slug/not-numeric",
            "https://meta.discourse.org/t/my-slug/12345/not-numeric",
            "https://meta.discourse.org/t/my-slug/12345/0",
            "https://meta.discourse.org/t/12345/0",
            "https://meta.discourse.org/t/my-slug/12345/7/extra",
            "https://meta.discourse.org/t/my-slug/12345?page=2",
            "https://meta.discourse.org/t/my-slug/12345?PAGE=3",
            "https://meta.discourse.org/t/my-slug/12345?page=1&page=2",
            "https://meta.discourse.org/t/my-slug/12345?page=",
            "https://meta.discourse.org/t/my-slug/12345/9?page=2",
            "https://meta.discourse.org/c/general/4",
            "https://meta.discourse.org/raw/12345",
            "https://user:pass@meta.discourse.org/t/slug/12345",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                parsed.markdown_advertisement(&url, false).is_none(),
                "must reject {bad}"
            );
        }

        // Explicit `<link rel="alternate" type="text/markdown">` takes precedence over Discourse synthesis.
        let explicit = ParsedHtml::parse(
            r#"<html><head>
                <meta name="generator" content="Discourse 3.3">
                <link rel="alternate" type="text/markdown" href="/custom.md">
            </head><body></body></html>"#,
        );
        let url = Url::parse("https://meta.discourse.org/t/slug/12345").unwrap();
        assert_eq!(
            explicit
                .markdown_advertisement(&url, false)
                .as_ref()
                .map(Url::as_str),
            Some("https://meta.discourse.org/custom.md")
        );

        // Non-Discourse generator or `<meta>` in `<body>` must not synthesize `/raw/<id>`.
        for ignored_html in [
            r#"<html><head><meta name="generator" content="WordPress 6.5"></head><body></body></html>"#,
            r#"<html><head></head><body><meta name="generator" content="Discourse 3.3"></body></html>"#,
        ] {
            let doc = ParsedHtml::parse(ignored_html);
            assert!(doc.markdown_advertisement(&url, false).is_none());
        }
    }

    #[test]
    fn micro_control_live_check_scales_linearly_on_deeply_nested_dom() {
        let depth = 600usize;
        let buttons = 600usize;
        let mut html = String::with_capacity(depth * 24 + buttons * 32 + 128);
        html.push_str("<!doctype html><html><body><main>");
        for i in 0..depth {
            if i % 2 == 0 {
                html.push_str("<div>");
            } else {
                html.push_str("<marquee>");
            }
        }
        html.push_str("<p>Deeply nested target prose survives intact.</p>");
        for _ in 0..buttons {
            html.push_str("<button type=\"button\">Reply</button>");
        }
        for i in (0..depth).rev() {
            if i % 2 == 0 {
                html.push_str("</div>");
            } else {
                html.push_str("</marquee>");
            }
        }
        html.push_str("</main></body></html>");

        let base = Url::parse("https://deep.example.org/thread").unwrap();
        let started = std::time::Instant::now();
        let (md, _, _, _) = ParsedHtml::parse(&html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "expected linear-time micro-control pruning on deeply nested DOM, took {elapsed:?}"
        );
        assert!(
            md.contains("Deeply nested target prose survives intact."),
            "{md}"
        );
        assert!(!md.contains("Reply"), "{md}");
    }

    #[test]
    fn pre_internal_toolbar_preserves_nested_cm_line_and_nested_pre() {
        let base = Url::parse("https://docs.example.dev/editor").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <pre><code>first()</code><div><div class="cm-line"><button>▾</button>second()</div></div></pre>
            <pre><code>outer_code()</code><div><button>Copy</button><pre><code>nested_pre_code()</code></pre></div></pre>
            <pre><code>with_gutter()</code><div><div class="cm-gutters"><span role="button">▾</span></div><span>gutter_sibling_kept()</span></div></pre>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("first()"), "{md}");
        assert!(
            md.contains("second()"),
            "nested .cm-line must survive: {md}"
        );
        assert!(md.contains("outer_code()"), "{md}");
        assert!(
            md.contains("nested_pre_code()"),
            "nested <pre> must survive: {md}"
        );
        assert!(md.contains("with_gutter()"), "{md}");
        assert!(
            md.contains("gutter_sibling_kept()"),
            "wrapper containing .cm-gutters must survive: {md}"
        );
        assert!(!md.contains("Copy"), "{md}");
        assert!(!md.contains('▾'), "{md}");
    }

    #[test]
    fn external_pre_sibling_toolbar_preserves_figcaption_labels_links_and_filename_headers() {
        let base = Url::parse("https://docs.example.dev/snippets").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <figure>
                <figcaption>Listing 1: <a href="/src/lib.rs">src/lib.rs</a> <button type="button">Copy</button></figcaption>
                <pre><code class="language-rust">pub fn fig_code() {}</code></pre>
            </figure>
            <div class="code-block">
                <label>Configuration File</label>
                <pre><code class="language-toml">key = "val"</code></pre>
            </div>
            <div class="code-block">
                <div class="code-header"><a href="/blob/main/app.rs">app.rs</a><button type="button">CopyLinkHdr</button></div>
                <pre><code class="language-rust">fn linked_header() {}</code></pre>
            </div>
            <div class="code-block">
                <div class="code-header"><span>src/main.rs</span><button type="button">CopyFileBtn</button></div>
                <pre><code class="language-rust">fn filename_header() {}</code></pre>
            </div>
            <div class="code-block">
                <pre><code class="language-sh">echo pure_toolbar</code></pre>
                <div class="code-toolbar"><button type="button">CopyPure</button></div>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        // `<figcaption>` with navigable link stays intact.
        assert!(md.contains("Listing 1:"), "{md}");
        assert!(
            md.contains("[src/lib.rs](https://docs.example.dev/src/lib.rs)"),
            "{md}"
        );
        assert!(md.contains("pub fn fig_code() {}"), "{md}");
        // `<label>` caption stays intact.
        assert!(md.contains("Configuration File"), "{md}");
        // External sibling containing a navigable `<a href="...">` is excluded from toolbar detaching.
        assert!(
            md.contains("[app.rs](https://docs.example.dev/blob/main/app.rs)"),
            "{md}"
        );
        assert!(md.contains("CopyLinkHdr"), "{md}");
        // External sibling header with filename text + button detaches ONLY the button, keeping `src/main.rs`.
        assert!(md.contains("src/main.rs"), "filename must survive: {md}");
        assert!(
            !md.contains("CopyFileBtn"),
            "copy button inside header must be detached: {md}"
        );
        // Pure control toolbar with zero non-control text is detached completely.
        assert!(md.contains("echo pure_toolbar"), "{md}");
        assert!(!md.contains("CopyPure"), "{md}");
    }

    #[test]
    fn repeated_micro_controls_preserve_global_distinct_fragments_and_form_buttons() {
        let base = Url::parse("https://docs.example.org/spec").unwrap();
        let html = r##"<!doctype html><html><body><main>
            <h1>Specification</h1>
            <p>Clause A (<a href="#note-1">[1]</a>, see <a href="#sec-1">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause B (<a href="#note-2">[1]</a>, see <a href="#sec-2">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause C (<a href="#note-3">[1]</a>, see <a href="#sec-3">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause D (<a href="#note-4">[1]</a>, see <a href="#sec-4">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause E (<a href="#note-5">[1]</a>, see <a href="#sec-5">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <form action="/a"><input name="item" value="1"><button type="button">Apply</button></form>
            <form action="/b"><input name="item" value="2"><button type="button">Apply</button></form>
            <form action="/c"><input name="item" value="3"><button type="button">Apply</button></form>
            <div>
                <button type="submit">SaveRow</button>
                <button type="submit">SaveRow</button>
                <button type="submit">SaveRow</button>
                <button formaction="/x">RunTask</button>
                <button formaction="/y">RunTask</button>
                <button formaction="/z">RunTask</button>
                <button type="button">NoiseBtn</button>
                <button type="button">NoiseBtn</button>
                <button type="button">NoiseBtn</button>
            </div>
        </main></body></html>"##;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        // Distinct `#fragment` anchors and repeated inline prose cross-references are preserved
        // (first same-page fragment keeps its link target; repeats keep clean inline text).
        assert_eq!(doc.content.matches("[1]").count(), 5, "{}", doc.content);
        assert_eq!(doc.content.matches("[here]").count(), 5, "{}", doc.content);
        assert!(
            doc.content.contains("[Section 2.5](#sec-ref)"),
            "{}",
            doc.content
        );
        assert_eq!(
            doc.content.matches("Section 2.5").count(),
            5,
            "{}",
            doc.content
        );
        // Standalone repeated anchors pointing to the exact same `#dup` fragment are still pruned.
        assert!(!doc.content.contains("SameFrag"), "{}", doc.content);
        // Buttons inside `<form>`, with `type="submit"`, or with `formaction` are preserved.
        assert!(doc.content.contains("Apply"), "{}", doc.content);
        assert!(doc.content.contains("SaveRow"), "{}", doc.content);
        assert!(doc.content.contains("RunTask"), "{}", doc.content);
        // Plain repeated buttons outside forms are still pruned.
        assert!(!doc.content.contains("NoiseBtn"), "{}", doc.content);
    }

    #[test]
    fn external_pre_sibling_toolbar_preserves_wrapped_oversized_controls() {
        let base = Url::parse("https://docs.example.dev/toolbar").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <div class="code-block">
                <pre><code class="language-rust">fn kept_with_oversized() {}</code></pre>
                <div><button>Very long descriptive action label over thirty two bytes</button></div>
            </div>
            <div class="code-block">
                <pre><code class="language-rust">fn kept_with_mixed() {}</code></pre>
                <div><button>CopyMix</button><button>Another very long descriptive button label exceeding limit</button></div>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("fn kept_with_oversized() {}"), "{md}");
        assert!(
            md.contains("Very long descriptive action label over thirty two bytes"),
            "wrapped oversized button must survive external toolbar pruning: {md}"
        );
        assert!(md.contains("fn kept_with_mixed() {}"), "{md}");
        assert!(
            md.contains("Another very long descriptive button label exceeding limit"),
            "oversized sibling control in mixed wrapper must survive: {md}"
        );
        assert!(
            !md.contains("CopyMix"),
            "short control in mixed wrapper is still pruned: {md}"
        );
    }

    #[test]
    fn visible_password_input_metric_tracks_visibility_and_excluded_containers() {
        // Standalone visible password input (even outside <form> or with non-login submit) sets has_visible_password_input.
        for html in [
            r#"<main><input type="password" name="pw"></main>"#,
            r#"<main><form><input type="password"><button>Sign up</button></form></main>"#,
            r#"<main><form><input type="password"><button>Log in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                m.has_visible_password_input,
                "expected has_visible_password_input: {html}"
            );
        }

        // Hidden elements and excluded chrome containers keep has_visible_password_input == false.
        for html in [
            r#"<div hidden><input type="password"></div>"#,
            r#"<div style="display:none"><input type="password"></div>"#,
            r#"<div aria-hidden="true"><input type="password"></div>"#,
            r#"<main><input type="password" hidden></main>"#,
            r#"<header><input type="password"></header>"#,
            r#"<nav><input type="password"></nav>"#,
            r#"<aside><input type="password"></aside>"#,
            r#"<dialog open><input type="password"></dialog>"#,
            r#"<div role="dialog"><input type="password"></div>"#,
            r#"<div role="navigation"><input type="password"></div>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                !m.has_visible_password_input,
                "must NOT set has_visible_password_input: {html}"
            );
        }
    }

    #[test]
    fn closed_details_hides_non_summary_login_forms_while_open_details_exposes_them() {
        let closed = r#"<main><p>Short article.</p><details><summary>Account</summary><form><input type="password"><button>Sign in</button></form></details></main>"#;
        let mc = ParsedHtml::parse(closed).text_metrics();
        assert!(mc.has_password_input);
        assert!(!mc.has_visible_password_input);
        assert!(!mc.has_visible_login_form);

        let open = r#"<main><p>Short article.</p><details open><summary>Account</summary><form><input type="password"><button>Sign in</button></form></details></main>"#;
        let mo = ParsedHtml::parse(open).text_metrics();
        assert!(mo.has_password_input);
        assert!(mo.has_visible_password_input);
        assert!(mo.has_visible_login_form);

        // Only the first direct `<summary>` child is visible in a closed `<details>`.
        let second_summary = r#"<main><details><summary>First</summary><summary><form><input type="password"><button>Log in</button></form></summary></details></main>"#;
        let ms = ParsedHtml::parse(second_summary).text_metrics();
        assert!(ms.has_password_input);
        assert!(!ms.has_visible_password_input);
        assert!(!ms.has_visible_login_form);
    }

    #[test]
    fn deeply_nested_hidden_divs_wrapping_h1_prune_in_linear_time() {
        let depth = 1_400usize;
        let mut html = String::with_capacity(depth * 25 + 64);
        html.push_str("<!doctype html><html><body>");
        for _ in 0..depth {
            html.push_str("<div class=\"hidden\">");
        }
        html.push_str("<h1>Heading</h1><p>Protected prose.</p>");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");

        let base = Url::parse("https://deep.example.org/hidden-h1").unwrap();
        let started = std::time::Instant::now();
        let (md, _, _, _) = ParsedHtml::parse(&html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expected O(N) pruning on deep hidden chain with <h1>, took {elapsed:?}"
        );
        assert!(md.contains("Heading"), "{md}");
        assert!(md.contains("Protected prose."), "{md}");
    }

    #[test]
    fn many_skip_links_in_one_box_prune_in_linear_time() {
        let links = "<a href=\"#main\">Skip to main</a>".repeat(6_000);
        for (rest, expected) in [
            // The box goes with its links, or each link goes alone.
            ("", "Prose stays."),
            ("<a href=\"/news\">News</a>", "News\nProse stays."),
            ("Words", "Words\nProse stays."),
        ] {
            let html = format!("<body><div>{links}{rest}</div><p>Prose stays.</p></body>");
            let started = std::time::Instant::now();
            let text = ParsedHtml::parse(&html).into_plain_text(ExtractionScope::Clean);
            let elapsed = started.elapsed();
            assert!(
                text.ends_with(expected),
                "{rest:?}: {:?}",
                &text[..text.len().min(200)]
            );
            assert!(
                elapsed < std::time::Duration::from_secs(3),
                "expected O(N) pruning of skip links beside {rest:?}, took {elapsed:?}"
            );
        }
    }

    #[test]
    fn plain_text_keeps_indentation_of_code_only() {
        for (html, expected) in [
            ("<pre>  a\n    b\n</pre>", "  a\n    b"),
            ("<p>  x</p><pre>\n\tif\n\t\tgo  \n</pre>  y", "x\n\tif\n\t\tgo\ny"),
            // Blank lines are kept as in the rest of the text: one at a time, none at either end.
            ("<pre>\n\n  a\n \n\n  b\n\n</pre>", "  a\n\n  b"),
            ("<pre>  a</pre><pre>  b</pre>", "  a\n  b"),
            ("<pre><div>  a</div><div>  b</div></pre>   <p> c</p>", "  a\n  b\nc"),
            ("<table><tr><td><pre>  a\n   b</pre></td><td> c</td></tr></table>", "  a\n   b\nc"),
            ("<p>a<br>   b</p><p>&nbsp; c</p>", "a\nb\nc"),
            // A note stands within a line of text, and so does the code in it.
            (
                "<div>a<span class=ltx_note><span class=ltx_note_content><pre>  b\n    c</pre></span></span></div><pre>  d</pre>",
                "a [b c]\n  d",
            ),
        ] {
            assert_eq!(
                ParsedHtml::parse(html).into_plain_text(ExtractionScope::Clean),
                expected,
                "{html}"
            );
        }
    }

    #[test]
    fn whitespace_padded_aria_roles_preserve_external_tablist_and_landmark_parents() {
        let base = Url::parse("https://docs.example.dev/tabs").unwrap();
        let html = r#"<!doctype html><html><body>
            <div role=" main ">
                <div class="code-tabs">
                    <div role=" tablist "><button type="button">RustTab</button><button type="button">GoTab</button></div>
                    <pre><code class="language-rust">fn tab_code() {}</code></pre>
                </div>
                <div class="code-block">
                    <div class="code-toolbar"><span role=" button ">CopyTrim</span></div>
                    <pre><code class="language-rust">fn trimmed_btn() {}</code></pre>
                </div>
                <pre><code class="language-rust">fn main_sibling() {}</code></pre>
                <button type="button">MainAction</button>
            </div>
        </body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("RustTab"), "padded tablist must survive: {md}");
        assert!(md.contains("GoTab"), "padded tablist must survive: {md}");
        assert!(md.contains("fn tab_code() {}"), "{md}");
        assert!(md.contains("fn trimmed_btn() {}"), "{md}");
        assert!(
            !md.contains("CopyTrim"),
            "padded role=\" button \" toolbar control must be pruned: {md}"
        );
        assert!(
            md.contains("MainAction"),
            "padded role=\" main \" parent must not treat sibling button as code toolbar: {md}"
        );
    }

    #[test]
    fn article_scope_matches_whitespace_padded_and_mixed_case_main_landmark() {
        let base = Url::parse("https://docs.example.dev/guide").unwrap();
        let make_html = |role: &str| {
            format!(
                r#"<!doctype html><html><body>
                <section class="intro-shell"><p>{filler}</p></section>
                <div role="{role}">
                    <h1>Guide</h1>
                    <p>Primary guide body with plenty of substantive prose so it exceeds the one hundred byte article root landmark threshold comfortably.</p>
                </div>
            </body></html>"#,
                filler = "Peripheral marketing copy outside the main landmark. ".repeat(8),
            )
        };

        let render = |role: &str| {
            ParsedHtml::parse(&make_html(role))
                .into_markdown_with_gates(
                    ExtractionScope::Article,
                    RevealPolicy::None,
                    &base,
                    true,
                    true,
                )
                .0
        };

        let canonical = render("main");
        assert!(canonical.contains("Primary guide body"), "{canonical}");
        assert!(
            !canonical.contains("Peripheral marketing copy"),
            "article scope should isolate role=\"main\": {canonical}"
        );
        assert_eq!(render(" main "), canonical);
        assert_eq!(render(" MAIN "), canonical);
        assert_eq!(render("region main"), canonical);
        assert!(
            render("note").contains("Peripheral marketing copy"),
            "control without main role should fall back to longer section"
        );
    }

    #[test]
    fn aria_hidden_leaves_the_same_out_of_aria_tables_however_it_is_written() {
        let base = Url::parse("https://status.example.dev/plans").unwrap();
        let read = |hidden: &str, scope: ExtractionScope| {
            let row = |cell: &str, [a, b, c]: [&str; 3]| {
                format!("<div role=row><div role={cell}>{a}</div><div role={cell} aria-hidden='{hidden}'>{b}</div><div role={cell}>{c}</div></div>")
            };
            let html = format!(
                "<!doctype html><main><h1>Plans</h1><div role=table>{}{}<div role=row aria-hidden='{hidden}'><div role=cell>old</div><div role=cell>old</div><div role=cell>old</div></div>{}</div></main>",
                row("columnheader", ["Plan", "Internal", "Price"]),
                row("cell", ["Starter", "secret", "$1"]),
                row("cell", ["Pro", "secret", "$2"]),
            );
            let options = crate::extract::ExtractOptions {
                scope,
                ..Default::default()
            };
            let read = crate::extract::extract_document(&html, &base, Some("text/html"), &options);
            read.unwrap().content
        };
        for scope in [
            ExtractionScope::Clean,
            ExtractionScope::Article,
            ExtractionScope::Full,
        ] {
            let expected = "| Plan | Price |\n| --- | --- |\n| Starter | $1 |\n| Pro | $2 |";
            for hidden in ["true", "TRUE", " true "] {
                let text = read(hidden, scope);
                assert!(text.contains(expected), "{hidden:?} {scope:?}: {text}");
            }
            assert!(read("false", scope).contains("| Starter | secret | $1 |"));
        }
    }

    #[test]
    fn aria_table_grid_and_treegrid_preserve_repeated_button_cells_like_native_table() {
        let base = Url::parse("https://status.example.dev/plans").unwrap();
        let native_html = r#"<!doctype html><html><body><main>
            <table>
                <thead><tr><th>Plan</th><th>Status</th></tr></thead>
                <tbody>
                    <tr><td>Starter</td><td><button type="button">Available</button></td></tr>
                    <tr><td>Pro</td><td><button type="button">Available</button></td></tr>
                    <tr><td>Enterprise</td><td><button type="button">Available</button></td></tr>
                </tbody>
            </table>
        </main></body></html>"#;

        let make_aria_html = |role: &str, cell_role: &str| {
            format!(
                r#"<!doctype html><html><body><main>
                <div role="{role}">
                    <div role="row">
                        <div role="columnheader">Plan</div>
                        <div role="columnheader">Status</div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Starter</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Pro</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Enterprise</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                </div>
            </main></body></html>"#
            )
        };

        let find_opts = crate::extract::ExtractOptions {
            find: Some("Available".into()),
            ..Default::default()
        };
        let native_doc = crate::extract::extract_document(
            native_html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        let native_find =
            crate::extract::extract_document(native_html, &base, Some("text/html"), &find_opts)
                .unwrap();
        assert_eq!(
            native_find.find_result.as_ref().map(|r| r.total_matches),
            Some(3),
            "{}",
            native_doc.content
        );

        for (role, cell_role) in [
            ("grid", "gridcell"),
            (" grid ", "gridcell"),
            ("table", "cell"),
            ("treegrid", "gridcell"),
        ] {
            let html = make_aria_html(role, cell_role);
            let doc = crate::extract::extract_document(
                &html,
                &base,
                Some("text/html"),
                &crate::extract::ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(
                doc.content, native_doc.content,
                "ARIA role={role:?} must match native <table> output:\n{}",
                doc.content
            );
            let found =
                crate::extract::extract_document(&html, &base, Some("text/html"), &find_opts)
                    .unwrap();
            assert_eq!(
                found.find_result.as_ref().map(|r| r.total_matches),
                Some(3),
                "ARIA role={role:?} --find Available must return 3 matches:\n{}",
                doc.content
            );
        }

        // Inverse control: repeated micro-control buttons outside a table/grid are still pruned.
        let outside_html = r#"<!doctype html><html><body><main>
            <h1>Plans</h1>
            <p>Starter tier <button type="button">Available</button></p>
            <p>Pro tier <button type="button">Available</button></p>
            <p>Enterprise tier <button type="button">Available</button></p>
        </main></body></html>"#;
        let outside_find =
            crate::extract::extract_document(outside_html, &base, Some("text/html"), &find_opts)
                .unwrap();
        assert_eq!(
            outside_find.find_result.as_ref().map(|r| r.total_matches),
            Some(0),
            "repeated buttons outside tables/grids should still be suppressed"
        );
    }

    #[test]
    fn clean_scope_preserves_substantial_non_link_sibling_beside_link_dense_toolbar_and_prunes_short_chrome(
    ) {
        let base = Url::parse("https://legal.example.com/storage/sla").unwrap();
        let html = r#"<!doctype html><html><head><title>Storage SLA</title></head><body>
            <div class="page">
                <section>
                    <h1>Storage SLA</h1>
                    <p>Standard storage provides 99.95% monthly uptime across multi-region locations.</p>
                </section>
                <section data-module="version-history">
                    <div id="module-6"><div class="wrap"><div class="inner">
                        <div><strong>Previous versions </strong><em>(Last modified December 20, 2026)</em></div>
                        <div role="toolbar">
                            <span><a href="/archive/sla-20261014">October 14, 2026</a></span>
                            <span><a href="/archive/sla-20260401">April 1, 2026</a></span>
                            <span><a href="/archive/sla-20250304">March 4, 2025</a></span>
                            <span><a href="/archive/sla-20241118">November 18, 2024</a></span>
                            <span><a href="/archive/sla-20211119">November 19, 2021</a></span>
                            <span><a href="/archive/sla-20210624">June 24, 2021</a></span>
                            <span><a href="/archive/sla-20200109">January 9, 2020</a></span>
                            <span><a href="/archive/sla-20190819">August 19, 2019</a></span>
                            <span><a href="/archive/sla-20181011">October 11, 2018</a></span>
                            <span><a href="/archive/sla-20161020">October 20, 2016</a></span>
                            <span><a href="/archive/sla-20161004">October 4, 2016</a></span>
                        </div>
                    </div></div></div>
                </section>
                <div class="short-nav">
                    <div>Quick links</div>
                    <div role="toolbar">
                        <a href="/docs">Docs</a>
                        <a href="/pricing">Pricing</a>
                        <a href="/status">Status</a>
                        <a href="/blog">Blog</a>
                    </div>
                </div>
                <div class="bare-links">
                    <span>Long navigation header exceeding thirty two bytes here</span>
                    <a href="/one">Alpha One</a>
                    <a href="/two">Beta Two</a>
                    <a href="/three">Gamma Three</a>
                    <a href="/four">Delta Four</a>
                    <a href="/five">Epsilon Five</a>
                    <a href="/six">Zeta Six</a>
                    <a href="/seven">Eta Seven</a>
                    <a href="/eight">Theta Eight</a>
                    <a href="/nine">Iota Nine</a>
                    <a href="/ten">Kappa Ten</a>
                    <a href="/eleven">Lambda Eleven</a>
                </div>
                <div class="newsletter">
                    <p>Subscribe to our weekly engineering newsletter for releases and events.</p>
                    <ul>
                        <li><a href="/rss">RSS Feed</a></li>
                        <li><a href="/x">Social X</a></li>
                        <li><a href="/gh">GitHub Repo</a></li>
                    </ul>
                </div>
            </div>
        </body></html>"#;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        // Substantial non-link metadata sibling survives while its archive link toolbar is pruned.
        assert!(doc.content.contains("Previous versions"), "{}", doc.content);
        assert!(
            doc.content.contains("(Last modified December 20, 2026)"),
            "{}",
            doc.content
        );
        assert!(
            !doc.content.contains("October 14, 2026") && !doc.content.contains("April 1, 2026"),
            "link-dense archive toolbar must still be pruned:\n{}",
            doc.content
        );
        // Inverse 1: short (<32 B) menu label beside a link toolbar stays pruned with its box.
        assert!(
            !doc.content.contains("Quick links") && !doc.content.contains("Pricing"),
            "short nav label and toolbar must stay pruned:\n{}",
            doc.content
        );
        // Inverse 2: bare direct `<a>` chips beside a long label are not separately prunable -> whole box pruned.
        assert!(
            !doc.content
                .contains("Long navigation header exceeding thirty two bytes here")
                && !doc.content.contains("Alpha One"),
            "bare link strip beside label must stay pruned:\n{}",
            doc.content
        );
        // Inverse 3: explicit link-chrome class (`newsletter`) still prunes its blurb and links.
        assert!(
            !doc.content
                .contains("Subscribe to our weekly engineering newsletter")
                && !doc.content.contains("RSS Feed"),
            "newsletter chrome must stay pruned:\n{}",
            doc.content
        );
    }

    #[test]
    fn manual_nav_chrome_prunes_pagination_chrome_and_preserves_content_tables_and_headings() {
        let base = Url::parse("https://docs.example.org/manual/api.html").unwrap();
        let html = r##"<!doctype html><html><head><title>Cursor API</title></head><body>
            <div id="docContent">
                <table width="100%" summary="Navigation header">
                    <tr><th colspan="3">Standalone Banner</th></tr>
                    <tr>
                        <td><a href="prev.html">&larr; Prev</a></td>
                        <td><a href="up.html">Up</a></td>
                        <td><a href="next.html">Next &rarr;</a></td>
                    </tr>
                </table>

                <div class="navheader">
                    <a href="prev.html">Previous</a> |
                    <a href="index.html">Home</a> |
                    <a href="next.html">Next</a>
                    <hr>
                </div>

                <div class="navheader">
                    <h1>Cursor API</h1>
                    <table summary="Navigation header">
                        <tr>
                            <td><a href="prev.html">Prev</a></td>
                            <td><a href="next.html">Next</a></td>
                        </tr>
                    </table>
                </div>

                <div class="doc-section">
                    <p>This manual describes cursor movement methods across result sets.</p>
                    <table>
                        <thead><tr><th>Method</th><th>Target</th><th>Behavior</th></tr></thead>
                        <tbody>
                            <tr><td><a href="#prev">Prev</a></td><td><a href="#home">Home</a></td><td>Moves backward to the previous item.</td></tr>
                            <tr><td><a href="#next">Next</a></td><td><a href="#up">Up</a></td><td>Advances forward or ascends to the parent scope.</td></tr>
                        </tbody>
                    </table>
                    <table summary="Navigation header">
                        <thead><tr><th>Key</th><th>Label</th></tr></thead>
                        <tbody>
                            <tr><td><a href="#p">Prev</a></td><td><a href="#n">Next</a></td></tr>
                        </tbody>
                    </table>
                    <table summary="Navigation footer">
                        <tr>
                            <td><a href="a.html">Home</a></td>
                            <td><a href="b.html">Home</a></td>
                        </tr>
                    </table>
                </div>

                <div class="navfooter">
                    <p>Important deprecation notice retained beside the footer pagination table.</p>
                    <table summary="Navigation footer">
                        <tr>
                            <td><a href="old.html">Prev</a></td>
                            <td><a href="up.html">Up</a></td>
                            <td><a href="new.html">Next</a></td>
                        </tr>
                        <tr>
                            <td>OLD SECTION</td>
                            <td><a href="home.html">Home</a></td>
                            <td>NEW SECTION</td>
                        </tr>
                    </table>
                </div>

                <div class="navheader">
                    <h2>Overview Section Kept</h2>
                    <p>Substantial wrapper prose that must never be pruned as navigation chrome.</p>
                </div>
            </div>
        </body></html>"##;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        let out = &doc.content;

        // Positive cases: standalone summary nav table, link-only navheader, and inner nav tables are pruned.
        for dropped in [
            "Standalone Banner",
            "Previous",
            "OLD SECTION",
            "NEW SECTION",
            "prev.html",
            "next.html",
            "old.html",
            "new.html",
        ] {
            assert!(
                !out.contains(dropped),
                "expected `{dropped}` pruned:\n{out}"
            );
        }

        // Inverse 1: API comparison table containing Prev/Next/Up/Home inside a doc wrapper stays intact.
        for kept in [
            "Method",
            "Behavior",
            "Moves backward to the previous item.",
            "Advances forward or ascends to the parent scope.",
        ] {
            assert!(out.contains(kept), "expected `{kept}` preserved:\n{out}");
        }

        // Inverse 2: Summary-tagged data table with 2 non-empty `<th>` columns stays intact.
        assert!(out.contains("Key") && out.contains("Label"), "{out}");

        // Inverse 3: Summary-tagged table with only 1 distinct pagination token (`Home` twice) stays intact.
        assert!(out.contains("a.html") && out.contains("b.html"), "{out}");

        // Inverse 4: Wrapper holding `<h1>` or prose `<p>` keeps its heading/prose even when inner nav table is pruned.
        assert!(out.contains("# Cursor API"), "{out}");
        assert!(
            out.contains(
                "Important deprecation notice retained beside the footer pagination table."
            ),
            "{out}"
        );
        assert!(out.contains("Overview Section Kept"), "{out}");
        assert!(
            out.contains(
                "Substantial wrapper prose that must never be pruned as navigation chrome."
            ),
            "{out}"
        );
    }

    #[test]
    fn svg_and_shadow_root_caps_record_exact_boundary_completeness() {
        use crate::extract::{CompletenessFlags, ExtractOptions, FindTerms, OutputFormat};

        let find_opts = |q: &str, format: OutputFormat| ExtractOptions {
            find: Some(FindTerms::from(q)),
            format,
            ..Default::default()
        };

        // SVG boundary triple: 31, 32 (+ duplicate & hidden), and 33 distinct visible labels.
        let make_svg = |count: usize, extras: &str| {
            let texts: String = (0..count)
                .map(|i| {
                    if i == 32 {
                        "<text>svg_cap_sentinel</text>".to_string()
                    } else {
                        format!("<text>lbl{i}</text>")
                    }
                })
                .collect();
            format!("<svg>{texts}{extras}</svg>")
        };
        let svg_url = Url::parse("https://example.org/diagram.svg").unwrap();

        for (count, extras) in [
            (31, ""),
            (
                32,
                "<text>lbl0</text><text style=\"display:none\">hidden_lbl</text>",
            ),
        ] {
            let svg = make_svg(count, extras);
            let parsed = Html::parse_document(&svg);
            let svg_node = parsed
                .elements()
                .find_map(|(n, e)| (e.name() == "svg").then_some(n))
                .unwrap();
            let collected = collect_svg_text_segments(svg_node, true);
            assert_eq!(collected.segments.len(), count);
            assert!(!collected.truncated, "count={count} extras={extras}");

            let doc = crate::extract::extract_document(
                &svg,
                &svg_url,
                Some("image/svg+xml"),
                &find_opts("svg_cap_sentinel", OutputFormat::Markdown),
            )
            .unwrap();
            assert!(!doc
                .completeness
                .contains(CompletenessFlags::SVG_LABELS_CAPPED));
            assert!(doc.find_result.as_ref().unwrap().certified_absent);
        }

        let svg_33 = make_svg(33, "");
        let parsed_33 = Html::parse_document(&svg_33);
        let svg_node_33 = parsed_33
            .elements()
            .find_map(|(n, e)| (e.name() == "svg").then_some(n))
            .unwrap();
        let collected_33 = collect_svg_text_segments(svg_node_33, true);
        assert_eq!(collected_33.segments.len(), 32);
        assert!(collected_33.truncated);

        let doc_33 = crate::extract::extract_document(
            &svg_33,
            &svg_url,
            Some("image/svg+xml"),
            &find_opts("svg_cap_sentinel", OutputFormat::Markdown),
        )
        .unwrap();
        assert!(doc_33
            .completeness
            .contains(CompletenessFlags::SVG_LABELS_CAPPED));
        assert!(!doc_33.find_result.as_ref().unwrap().certified_absent);

        // Declarative Shadow DOM boundary triple: 511, 512 (+ inert template), and 513 eligible roots.
        let make_shadow_html = |count: usize, extras: &str| {
            let hosts: String = (0..count)
                .map(|i| {
                    let mode = if i % 2 == 0 { "open" } else { "closed" };
                    let text = if i == 512 {
                        "shadow_cap_sentinel".to_string()
                    } else {
                        format!("shadow_{i}")
                    };
                    format!("<host-el><template shadowrootmode=\"{mode}\"><p>{text}</p></template></host-el>")
                })
                .collect();
            format!(
                "<!doctype html><html><head><title>Shadows</title></head><body><main>{hosts}{extras}</main></body></html>"
            )
        };
        let html_url = Url::parse("https://example.org/shadows").unwrap();

        for (count, extras) in [
            (511, ""),
            (
                512,
                "<template><p>ordinary_inert</p></template><template shadowrootmode=\"invalid\"><p>ignored</p></template>",
            ),
        ] {
            let html = make_shadow_html(count, extras);
            let parsed = ParsedHtml::parse(&html);
            assert!(!parsed.shadow_roots_capped(), "count={count}");
            let doc = crate::extract::extract_document(
                &html,
                &html_url,
                Some("text/html"),
                &find_opts("shadow_cap_sentinel", OutputFormat::Markdown),
            )
            .unwrap();
            assert!(!doc
                .completeness
                .contains(CompletenessFlags::SHADOW_ROOTS_CAPPED));
            assert!(doc.find_result.as_ref().unwrap().certified_absent);
        }

        let html_513 = make_shadow_html(513, "");
        assert!(ParsedHtml::parse(&html_513).shadow_roots_capped());
        for format in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc_513 = crate::extract::extract_document(
                &html_513,
                &html_url,
                Some("text/html"),
                &find_opts("shadow_cap_sentinel", format),
            )
            .unwrap();
            assert!(
                doc_513
                    .completeness
                    .contains(CompletenessFlags::SHADOW_ROOTS_CAPPED),
                "{format:?}"
            );
            assert!(
                !doc_513.find_result.as_ref().unwrap().certified_absent,
                "{format:?}"
            );
        }
        // Raw HTML output retains the un-unwrapped template verbatim.
        let doc_html = crate::extract::extract_document(
            &html_513,
            &html_url,
            Some("text/html"),
            &ExtractOptions {
                format: OutputFormat::Html,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!doc_html
            .completeness
            .contains(CompletenessFlags::SHADOW_ROOTS_CAPPED));
    }
}

mod expansion;
mod structure;

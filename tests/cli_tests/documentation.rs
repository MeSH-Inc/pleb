//! Docs/16 gate 10: generated reference blocks and documented invocations stay current.

use pleb::reference::{reference_table, ReferenceTable};
use std::path::Path;

const REFERENCE_DOCUMENTS: [&str; 2] = ["README-FULL.md", "llms-full.txt"];
const BLOCK_END: &str = "<!-- /pleb:reference -->";

fn block_start(name: &str) -> String {
    format!("<!-- pleb:reference {name} -->")
}

/// `text` with every reference block replaced by the generator's output, or the names of
/// blocks that are missing or repeated.
fn regenerated(text: &str) -> Result<String, Vec<String>> {
    let mut text = text.to_owned();
    let mut problems = Vec::new();
    for table in ReferenceTable::ALL {
        let start = block_start(table.name());
        let count = text.matches(&start).count();
        if count != 1 {
            problems.push(format!("{} appears {count} times", table.name()));
            continue;
        }
        let begin = text.find(&start).unwrap() + start.len();
        let end = begin
            + text[begin..]
                .find(BLOCK_END)
                .unwrap_or_else(|| panic!("{} block is not closed", table.name()));
        text.replace_range(begin..end, &format!("\n{}", reference_table(table)));
    }
    let blocks = text.matches("<!-- pleb:reference ").count();
    if blocks != ReferenceTable::ALL.len() {
        problems.push(format!(
            "{blocks} reference blocks, expected {}",
            ReferenceTable::ALL.len()
        ));
    }
    if problems.is_empty() {
        Ok(text)
    } else {
        Err(problems)
    }
}

/// Fails when a committed reference block differs from the generator's output; rewrites the
/// blocks when `PLEB_UPDATE_REFERENCE=1` is set.
#[test]
fn reference_blocks_are_current() {
    let update = std::env::var_os("PLEB_UPDATE_REFERENCE").is_some_and(|value| value == "1");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut stale = Vec::new();
    for document in REFERENCE_DOCUMENTS {
        let path = root.join(document);
        let committed = std::fs::read_to_string(&path).unwrap();
        let current = regenerated(&committed)
            .unwrap_or_else(|problems| panic!("{document}: {}", problems.join("; ")));
        if current != committed {
            if update {
                std::fs::write(&path, current).unwrap();
            } else {
                stale.push(document);
            }
        }
    }
    assert!(
        stale.is_empty(),
        "stale reference blocks in {stale:?}; run PLEB_UPDATE_REFERENCE=1 cargo test --features cronet --test cli_tests reference_blocks_are_current"
    );
}

/// Documents whose invocations are checked; generated reference blocks are skipped.
const INVOCATION_DOCUMENTS: [&str; 5] = [
    "skills/pleb/SKILL.md",
    "README.md",
    "llms.txt",
    "README-FULL.md",
    "llms-full.txt",
];

/// Code fragments of a Markdown document: each fenced code line and each inline code span,
/// outside generated reference blocks.
fn code_fragments(text: &str) -> Vec<String> {
    let mut fragments = Vec::new();
    let mut fenced = false;
    let mut generated = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("<!-- pleb:reference ") {
            generated = true;
            continue;
        }
        if trimmed.starts_with(BLOCK_END) {
            generated = false;
            continue;
        }
        if generated {
            continue;
        }
        if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            fragments.push(line.to_owned());
        } else {
            fragments.extend(
                line.split('`')
                    .skip(1)
                    .step_by(2)
                    .map(|span| span.replace("\\|", "|")),
            );
        }
    }
    fragments
}

/// Shell words of `fragment`, with quoted words kept whole and `#` comments dropped.
fn shell_words(fragment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for character in fragment.chars() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => word.push(character),
            (None, '"' | '\'') => quote = Some(character),
            (None, '#') if word.is_empty() => break,
            (None, _) if character.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (None, _) => word.push(character),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn is_separator(word: &str) -> bool {
    matches!(word, "|" | "||" | "&&" | ";" | "$(")
}

/// Checks one `pleb` invocation (the words after `pleb`) against the clap definition.
fn check_invocation(root: &clap::Command, words: &[String]) -> Result<(), String> {
    let global = |flag: &str| {
        root.get_arguments().any(|argument| {
            argument.is_global_set() && argument.get_long() == Some(flag)
                || argument.is_global_set()
                    && flag.len() == 1
                    && argument.get_short() == flag.chars().next()
        })
    };
    let mut command = root;
    let mut descended = false;
    let mut words = words.iter().peekable();
    while let Some(word) = words.next() {
        if is_separator(word) {
            break;
        }
        let word = word.trim_start_matches('[').trim_end_matches([']', ',']);
        let flag = word
            .strip_prefix("--")
            .or_else(|| word.strip_prefix('-').filter(|short| short.len() == 1));
        let Some(flag) = flag.filter(|flag| !flag.is_empty()) else {
            if word.is_empty() || !command.has_subcommands() {
                continue;
            }
            match command.find_subcommand(word) {
                Some(subcommand) => {
                    command = subcommand;
                    descended = true;
                    continue;
                }
                // A placeholder such as `<status|stop|run>` names no single subcommand.
                None if word.starts_with('<') || word.contains('|') => return Ok(()),
                None => return Err(format!("unknown subcommand '{word}'")),
            }
        };
        let (flag, inline_value) = match flag.split_once('=') {
            Some((flag, _)) => (flag, true),
            None => (flag, false),
        };
        if matches!(flag, "help" | "version") {
            continue;
        }
        let own = command.get_arguments().find(|argument| {
            argument.get_long() == Some(flag)
                || flag.len() == 1 && argument.get_short() == flag.chars().next()
        });
        let argument = match own {
            Some(argument) if descended || argument.is_global_set() => argument,
            _ if global(flag) => root
                .get_arguments()
                .find(|argument| {
                    argument.get_long() == Some(flag)
                        || flag.len() == 1 && argument.get_short() == flag.chars().next()
                })
                .unwrap(),
            _ if descended => {
                return Err(format!(
                    "pleb {} defines no option --{flag}",
                    command.get_name()
                ))
            }
            _ => {
                return Err(format!(
                    "--{flag} is not global and must follow the subcommand"
                ))
            }
        };
        if !inline_value && argument.get_action().takes_values() {
            words.next();
        }
    }
    Ok(())
}

/// The `{"name": "pleb_*", "arguments": {…}}` objects anywhere inside `value`.
fn tool_calls(value: &serde_json::Value, calls: &mut Vec<(String, serde_json::Value)>) {
    match value {
        serde_json::Value::Object(object) => {
            if let (Some(name), Some(arguments)) = (
                object.get("name").and_then(serde_json::Value::as_str),
                object.get("arguments"),
            ) {
                if name.starts_with("pleb_") {
                    calls.push((name.to_owned(), arguments.clone()));
                }
            }
            object.values().for_each(|value| tool_calls(value, calls));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|value| tool_calls(value, calls)),
        _ => {}
    }
}

/// Every documented `pleb <command> … --flag` names an option the command defines, global
/// options alone precede the subcommand, and every documented MCP tool call passes the
/// MCP parser.
#[test]
fn documented_invocations_use_existing_options() {
    use clap::CommandFactory;
    use pleb::arguments::{CdpEndpoint, ValidationContext};

    let mut root = pleb::cli::Cli::command();
    root.build();
    let context = ValidationContext {
        cdp_endpoint: Some(CdpEndpoint::LoopbackPage),
        proxy: false,
    };
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut problems = Vec::new();
    let mut invocations = 0;
    let mut calls = Vec::new();
    for document in INVOCATION_DOCUMENTS {
        let text = std::fs::read_to_string(base.join(document)).unwrap();
        let fragments = code_fragments(&text);
        for fragment in &fragments {
            let words = shell_words(fragment);
            for (index, word) in words.iter().enumerate() {
                let at_command = index == 0 || is_separator(&words[index - 1]);
                if word != "pleb" || !at_command {
                    continue;
                }
                invocations += 1;
                if let Err(problem) = check_invocation(&root, &words[index + 1..]) {
                    problems.push(format!("{document}: `{}`: {problem}", fragment.trim()));
                }
            }
        }
        let mut document_calls = Vec::new();
        for start in text.match_indices('{').map(|(start, _)| start) {
            let mut stream =
                serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
            if let Some(Ok(value)) = stream.next() {
                tool_calls(&value, &mut document_calls);
            }
        }
        // Nested objects are found again from their own opening brace.
        document_calls.dedup();
        calls.extend(document_calls.into_iter().map(|call| (document, call)));
    }
    calls.sort_by(|left, right| left.1 .0.cmp(&right.1 .0).then(left.0.cmp(right.0)));
    calls.dedup();
    for (document, (name, arguments)) in &calls {
        let arguments = arguments
            .as_object()
            .unwrap_or_else(|| panic!("{document}: {name} arguments are not an object"));
        if let Err(error) = pleb::mcp::plan_tool_call(name, arguments, &context) {
            problems.push(format!("{document}: {name} {arguments:?}: {error}"));
        }
    }
    assert!(
        problems.is_empty(),
        "stale documented options:\n{}",
        problems.join("\n")
    );
    assert!(invocations >= 100, "checked only {invocations} invocations");
    assert!(
        !calls.is_empty(),
        "no documented MCP tool calls were checked"
    );
}

#[test]
fn binary_only_library_boundary_is_preserved() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for policy in ["STABILITY.md", "SECURITY.md"] {
        assert!(
            root.join(policy).is_file(),
            "missing required 1.0 policy document: {policy}"
        );
    }

    let lib_rs = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(
        !lib_rs.contains("0.1.x"),
        "src/lib.rs still contains stale 0.1.x SemVer claim"
    );
    assert!(
        !lib_rs.contains("reqwest"),
        "src/lib.rs still contains stale reqwest transport reference"
    );
    let lines: Vec<&str> = lib_rs.lines().collect();
    let mut pub_mods = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("pub mod ") {
            pub_mods += 1;
            let prev = idx
                .checked_sub(1)
                .map(|i| lines[i].trim())
                .unwrap_or_default();
            assert_eq!(
                prev,
                "#[doc(hidden)]",
                "src/lib.rs line {} exports `{trimmed}` without #[doc(hidden)]",
                idx + 1
            );
        }
    }
    assert!(
        pub_mods > 0,
        "expected internal test-plumbing modules in src/lib.rs"
    );

    let transport_mod = std::fs::read_to_string(root.join("src/transport/mod.rs")).unwrap();
    for forbidden in ["pub mod cronet;", "pub mod cronet_ffi;", "pub mod http1;"] {
        assert!(
            !transport_mod.lines().any(|line| line.trim() == forbidden),
            "src/transport/mod.rs must not publicly expose `{forbidden}`"
        );
    }

    // S09 standing gate: zero stale `reqwest` references in primary docs or transport code.
    for doc in [
        "README.md",
        "README-FULL.md",
        "llms.txt",
        "llms-full.txt",
        "skills/pleb/SKILL.md",
        "src/transport/mod.rs",
        "src/transport/encoding.rs",
        "src/context.rs",
        "src/main.rs",
    ] {
        let text = std::fs::read_to_string(root.join(doc)).unwrap();
        assert!(
            !text.to_ascii_lowercase().contains("reqwest"),
            "{doc} still contains stale reqwest reference"
        );
    }

    // S16 standing doc-truth & supply-chain gates.
    let cargo_toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let msrv = cargo_toml
        .lines()
        .find_map(|line| {
            let rest = line.trim().strip_prefix("rust-version = \"")?;
            rest.strip_suffix('"')
        })
        .expect("Cargo.toml must declare rust-version");
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let readme_full = std::fs::read_to_string(root.join("README-FULL.md")).unwrap();
    assert!(
        readme_full.contains(&format!("rust-version = \"{msrv}\"")),
        "README-FULL.md must match Cargo.toml rust-version ({msrv})"
    );
    assert!(
        !readme_full.contains("tokio-tungstenite")
            && !readme_full.contains("rust-version = \"1.89\""),
        "README-FULL.md must not retain stale tokio-tungstenite or MSRV 1.89 claims"
    );
    let corpus_files = std::fs::read_dir(root.join("tests/corpus"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && !e.file_name().to_string_lossy().starts_with('.')
        })
        .count();
    assert!(
        readme.contains(&format!("`{corpus_files}` on-disk fixtures")),
        "README.md must match on-disk tests/corpus/ count ({corpus_files})"
    );
    for required in [
        "STABILITY.md",
        "SECURITY.md",
        "CHANGELOG.md",
        "THIRD_PARTY_NOTICES.md",
        "deny.toml",
        "data/native-deps.json",
        "docs/32-migration-0x-to-1.0.md",
    ] {
        assert!(
            root.join(required).is_file(),
            "missing required 1.0 release governance file: {required}"
        );
    }
    let notices = std::fs::read_to_string(root.join("THIRD_PARTY_NOTICES.md")).unwrap();
    // `scripts/generate-crate-notices.py` writes both the crate table and the license texts.
    let (_, crate_texts) = notices.split_once("\n## Appendix B.").unwrap();
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let mut crates = 0;
    for package in lock.split("[[package]]").skip(1) {
        let field = |key: &str| {
            package.lines().find_map(|line| {
                line.strip_prefix(key)?
                    .strip_prefix(" = \"")?
                    .strip_suffix('"')
            })
        };
        if field("source").is_none() {
            continue;
        }
        let (name, version) = (field("name").unwrap(), field("version").unwrap());
        crates += 1;
        assert!(
            notices.contains(&format!("\n| `{name}` | `{version}` |"))
                && crate_texts.contains(&format!("`{name} {version}`")),
            "`{name} {version}` has no license notice; run scripts/generate-crate-notices.py"
        );
    }
    assert!(
        crates > 100,
        "Cargo.lock parsing found only {crates} crates"
    );
    // Each component inside the Cronet library needs a table row and its license text.
    let (tables, texts) = notices.split_once("\n## Appendix A.").unwrap();
    for (component, heading) in [
        (
            "Chromium network stack and Cronet",
            "Chromium network stack and Cronet",
        ),
        ("BoringSSL, with fiat-crypto", "fiat-crypto"),
        ("Abseil", "Apache License 2.0"),
        ("Perfetto", "Perfetto"),
        ("URI Template", "Apache License 2.0"),
        ("LLVM runtime libraries", "LLVM runtime libraries"),
        ("QUICHE", "QUICHE"),
        ("Protocol Buffers", "Protocol Buffers"),
        ("Zstandard", "Zstandard"),
        ("double-conversion", "double-conversion"),
        ("modp_b64", "modp_b64"),
        ("SuperFastHash", "SuperFastHash"),
        ("Symbolize", "Symbolize"),
        ("Linux Syscall Support", "Linux Syscall Support"),
        ("Brotli", "Brotli"),
        ("simdutf", "simdutf"),
        ("CityHash", "CityHash"),
        ("utf8_range", "utf8_range"),
        ("zlib", "zlib"),
        ("ICU macros", "ICU macros"),
        ("Mozilla URL parser", "Mozilla URL parser"),
        ("NSPR time functions", "NSPR time functions"),
        ("Apple system headers", "Apple system headers"),
    ] {
        assert!(
            tables.contains(&format!("\n| {component} |")),
            "THIRD_PARTY_NOTICES.md must list Cronet component {component}"
        );
        assert!(
            texts.contains(&format!("\n### {heading}")),
            "THIRD_PARTY_NOTICES.md must include the license text for {component}"
        );
    }
}

/// Every non-hidden CLI subcommand, clap-declared/runtime `PLEB_*` env var, setup target,
/// network-flag host command, and daemon protocol version stays in sync across `README-FULL.md`
/// and `llms-full.txt`.
#[test]
fn subcommands_and_env_vars_are_documented() {
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    let mut root = pleb::cli::Cli::command();
    root.build();

    let mut required_commands = BTreeSet::new();
    let mut clap_envs = BTreeSet::new();
    let mut network_commands = BTreeSet::new();
    let mut setup_targets = BTreeSet::new();

    fn collect_envs(cmd: &clap::Command, out: &mut BTreeSet<String>) {
        for arg in cmd.get_arguments() {
            if let Some(env) = arg.get_env() {
                out.insert(env.to_string_lossy().into_owned());
            }
        }
        for sub in cmd.get_subcommands() {
            if !sub.is_hide_set() && sub.get_name() != "help" {
                collect_envs(sub, out);
            }
        }
    }
    collect_envs(&root, &mut clap_envs);

    for sub in root.get_subcommands() {
        let name = sub.get_name();
        if sub.is_hide_set() || name == "help" {
            continue;
        }
        required_commands.insert(format!("pleb {name}"));
        if sub
            .get_arguments()
            .any(|arg| arg.get_long() == Some("no-daemon"))
        {
            network_commands.insert(name.to_owned());
        }
        if name == "setup" {
            if let Some(target_arg) = sub
                .get_arguments()
                .find(|arg| arg.get_long() == Some("target"))
            {
                for val in target_arg.get_possible_values() {
                    let s = val.get_name();
                    if s != "all" {
                        setup_targets.insert(s.to_owned());
                    }
                }
            }
        }
        for child in sub.get_subcommands() {
            let child_name = child.get_name();
            if child.is_hide_set() || child_name == "help" {
                continue;
            }
            required_commands.insert(format!("pleb {name} {child_name}"));
            if child
                .get_arguments()
                .any(|arg| arg.get_long() == Some("no-daemon"))
            {
                network_commands.insert(format!("{name} {child_name}"));
            }
        }
    }

    let runtime_envs = [
        "BRAVE_API_KEY",
        "TAVILY_API_KEY",
        "SERPER_API_KEY",
        "EXA_API_KEY",
        "FIRECRAWL_API_KEY",
        "PARALLEL_API_KEY",
        "SEARXNG_URL",
        "PLEB_CREDENTIALS",
        "PLEB_WEB_BOT_AUTH_JWK",
        "PLEB_WEB_BOT_AUTH_AGENT",
        "PLEB_CDP_ACCESS_CLIENT_ID",
        "PLEB_CDP_ACCESS_CLIENT_SECRET",
        "PLEB_CDP_ACCESS_HOST",
        "PLEB_NO_SEARCH_CACHE",
        "PLEB_EXA_SEARCH_TYPE",
        "PLEB_PARALLEL_MODE",
        "PLEB_ASKPASS",
        "PLEB_FAILURE_LOG",
        "PLEB_HISTORY",
        "PLEB_HISTORY_TAG",
        "PLEB_NO_KEYCHAIN",
        "PLEB_CEF_RENDERER",
        "PLEB_CEF_MAX_SLOTS",
        "PLEB_NO_HOME_CEF",
        "PLEB_DAEMON_EXECUTABLE",
        "PLEB_CLAUDE_SETTINGS",
        "PLEB_CLAUDE_CONFIG",
        "PLEB_CODEX_CONFIG",
        "PLEB_ANTIGRAVITY_MCP_CONFIG",
        "PLEB_ANTIGRAVITY_HOOKS",
        "PLEB_ANTIGRAVITY_SETTINGS",
        "PLEB_OPENCODE_CONFIG",
        "PLEB_GEMINI_SETTINGS",
        "PLEB_CURSOR_MCP_CONFIG",
        "PLEB_CLAUDE_DESKTOP_CONFIG",
    ];
    for env in runtime_envs {
        clap_envs.insert(env.to_owned());
    }

    let proto = pleb::daemon::PROTOCOL_VERSION;
    let stale_proto = proto.saturating_sub(1);
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut problems = Vec::new();

    for document in REFERENCE_DOCUMENTS {
        let text = std::fs::read_to_string(base.join(document)).unwrap();
        for cmd in &required_commands {
            if !text.contains(cmd.as_str()) {
                problems.push(format!("{document}: missing subcommand `{cmd}`"));
            }
        }
        for env in &clap_envs {
            if !text.contains(env.as_str()) {
                problems.push(format!("{document}: missing env var `{env}`"));
            }
        }
        for target in &setup_targets {
            if !text.contains(target.as_str()) {
                problems.push(format!("{document}: missing setup target `{target}`"));
            }
        }
        if let Some((_, after)) = text.split_once("### Network Flags") {
            let intro = after
                .split_once("<!-- pleb:reference network -->")
                .map(|(head, _)| head)
                .unwrap_or("");
            for net_cmd in &network_commands {
                if !intro.contains(&format!("`{net_cmd}`")) {
                    problems.push(format!(
                        "{document}: ### Network Flags intro missing `{net_cmd}`"
                    ));
                }
            }
        } else {
            problems.push(format!("{document}: missing `### Network Flags` section"));
        }
        for stale in [
            format!("protocol {stale_proto}"),
            format!("protocol version `{stale_proto}`"),
            format!("`protocol.rs` v{stale_proto}"),
            "auth.json".to_owned(),
        ] {
            if text.contains(&stale) {
                problems.push(format!("{document}: contains stale reference `{stale}`"));
            }
        }
    }

    assert!(
        problems.is_empty(),
        "documentation parity drift:\n{}",
        problems.join("\n")
    );
}

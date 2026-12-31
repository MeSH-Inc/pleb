//! Correlated Rust formatters for escalation-only SPA structured APIs (`docs/89` §5.3).
//!
//! Invoked strictly when an anonymous `--source auto` HTML fetch classified as
//! `incomplete_shell` and escalated to an explicitly allowlisted metadata API
//! (`crates.io`, `osv.dev`, or JS-empty `npmjs.com`). Every projection marks
//! `CompletenessFlags::ALTERNATE_SUBSET` so `--find` never emits `certified_absent: true`.

use serde_json::Value;

use super::{
    CompletenessFlags, ExtractOptions, ExtractedDocument, ExtractedDocumentDraft, OutputFormat,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaFormatterKind {
    CratesIo,
    Osv,
    Npm,
}

pub(crate) fn detect_spa_formatter(api_url: &url::Url) -> Option<SpaFormatterKind> {
    let host = api_url.host_str()?;
    let path = api_url.path();
    if matches!(host, "crates.io" | "www.crates.io") && path.starts_with("/api/v1/crates/") {
        Some(SpaFormatterKind::CratesIo)
    } else if host == "api.osv.dev" && path.starts_with("/v1/vulns/") {
        Some(SpaFormatterKind::Osv)
    } else if host == "registry.npmjs.org" && path.ends_with("/latest") {
        Some(SpaFormatterKind::Npm)
    } else {
        None
    }
}

/// Format an escalated SPA metadata API payload using a correlated domain formatter.
/// Returns `None` if the JSON does not match the expected structure (caller falls back to
/// generic `data.rs` JSON extraction).
pub(crate) fn format_spa_api_draft(
    kind: SpaFormatterKind,
    body: &[u8],
    options: &ExtractOptions,
) -> Option<ExtractedDocumentDraft> {
    let val: Value = serde_json::from_slice(body).ok()?;
    let is_md = options.format == OutputFormat::Markdown;
    let (title, content) = match kind {
        SpaFormatterKind::CratesIo => format_crates_io(&val, is_md)?,
        SpaFormatterKind::Osv => format_osv(&val, is_md)?,
        SpaFormatterKind::Npm => format_npm(&val, is_md)?,
    };
    let mut doc = ExtractedDocument::plain(title, content, false);
    doc.mark_incomplete(CompletenessFlags::ALTERNATE_SUBSET);
    Some(doc.into())
}

fn str_field<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn esc_cell(s: &str) -> String {
    s.replace('|', "\\|")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_crates_io(val: &Value, is_md: bool) -> Option<(Option<String>, String)> {
    let krate = val.get("crate")?.as_object()?;
    let name = str_field(krate, "name")?;
    let max_stable = str_field(krate, "max_stable_version");
    let max_version = str_field(krate, "max_version");
    let newest_version = str_field(krate, "newest_version");
    let target_ver = max_stable.or(max_version).or(newest_version);

    // Correlated version selection: match `max_stable_version` (fallback `max_version` /
    // `newest_version` / first non-yanked entry), NEVER blindly taking `versions[0]`.
    let versions = val.get("versions").and_then(Value::as_array);
    let selected_version = versions.and_then(|arr| {
        if let Some(wanted) = target_ver {
            if let Some(v) = arr.iter().find(|v| {
                v.as_object()
                    .and_then(|m| str_field(m, "num"))
                    .is_some_and(|n| n == wanted)
            }) {
                return v.as_object();
            }
        }
        arr.iter()
            .filter_map(Value::as_object)
            .find(|m| !m.get("yanked").and_then(Value::as_bool).unwrap_or(false))
            .or_else(|| arr.first().and_then(Value::as_object))
    });

    let mut out = String::new();
    let ver_label = selected_version
        .and_then(|v| str_field(v, "num"))
        .or(target_ver)
        .unwrap_or("unknown");
    let heading = format!("{name} {ver_label}");
    if is_md {
        out.push_str(&format!("# {heading}\n\n"));
    } else {
        out.push_str(&format!("{heading}\n\n"));
    }
    if let Some(desc) = str_field(krate, "description") {
        out.push_str(desc);
        out.push_str("\n\n");
    }

    let mut rows: Vec<(&str, String)> = Vec::new();
    if let Some(v) = max_stable {
        rows.push(("Latest stable", v.to_owned()));
    }
    if let Some(v) = newest_version.filter(|&nv| Some(nv) != max_stable) {
        rows.push(("Newest version", v.to_owned()));
    }
    if let Some(v) = selected_version {
        if v.get("yanked").and_then(Value::as_bool).unwrap_or(false) {
            rows.push(("Yanked", "true".to_owned()));
        }
        if let Some(lic) = str_field(v, "license") {
            rows.push(("License", lic.to_owned()));
        }
        if let Some(msrv) = str_field(v, "rust_version") {
            rows.push(("Rust version (MSRV)", msrv.to_owned()));
        }
        if let Some(edition) = str_field(v, "edition") {
            rows.push(("Edition", edition.to_owned()));
        }
    }
    if let Some(dl) = krate.get("downloads").and_then(Value::as_u64) {
        rows.push(("Total downloads", dl.to_string()));
    }
    if let Some(recent) = krate.get("recent_downloads").and_then(Value::as_u64) {
        rows.push(("Recent downloads", recent.to_string()));
    }
    for (label, key) in [
        ("Documentation", "documentation"),
        ("Repository", "repository"),
        ("Homepage", "homepage"),
    ] {
        if let Some(link) = str_field(krate, key) {
            rows.push((label, link.to_owned()));
        }
    }
    if let Some(kws) = krate.get("keywords").and_then(Value::as_array) {
        let joined: Vec<&str> = kws.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            rows.push(("Keywords", joined.join(", ")));
        }
    }
    push_kv_block(&mut out, &rows, is_md);

    if let Some(arr) = versions {
        let recent_nums: Vec<String> = arr
            .iter()
            .filter_map(Value::as_object)
            .take(8)
            .filter_map(|v| {
                let num = str_field(v, "num")?;
                let yanked = v.get("yanked").and_then(Value::as_bool).unwrap_or(false);
                Some(if yanked {
                    format!("{num} (yanked)")
                } else {
                    num.to_owned()
                })
            })
            .collect();
        if !recent_nums.is_empty() {
            if is_md {
                out.push_str("\n## Recent Versions\n\n");
            } else {
                out.push_str("\n[Recent Versions]\n");
            }
            out.push_str(&recent_nums.join(", "));
            if arr.len() > 8 {
                out.push_str(&format!(" ... ({} total)", arr.len()));
            }
            out.push('\n');
        }
    }

    out.push_str("\nNote: crates.io API metadata omits page README prose; inspect repository or documentation links, or re-fetch with literal HTML for rendered page text.\n");
    Some((Some(heading), out.trim_end().to_owned()))
}

fn format_osv(val: &Value, is_md: bool) -> Option<(Option<String>, String)> {
    let obj = val.as_object()?;
    let id = str_field(obj, "id")?;
    let summary = str_field(obj, "summary");
    let title = match summary {
        Some(s) => format!("{id}: {s}"),
        None => id.to_owned(),
    };
    let mut out = String::new();
    if is_md {
        out.push_str(&format!("# {title}\n\n"));
    } else {
        out.push_str(&format!("{title}\n\n"));
    }
    if let Some(withdrawn) = str_field(obj, "withdrawn") {
        let banner = format!("WITHDRAWN ({withdrawn})");
        if is_md {
            out.push_str(&format!("**{banner}**\n\n"));
        } else {
            out.push_str(&format!("{banner}\n\n"));
        }
    }

    let mut rows: Vec<(&str, String)> = Vec::new();
    rows.push(("ID", id.to_owned()));
    if let Some(aliases) = obj.get("aliases").and_then(Value::as_array) {
        let list: Vec<&str> = aliases.iter().filter_map(Value::as_str).collect();
        if !list.is_empty() {
            rows.push(("Aliases", list.join(", ")));
        }
    }
    if let Some(pub_ts) = str_field(obj, "published") {
        rows.push(("Published", pub_ts.to_owned()));
    }
    if let Some(mod_ts) = str_field(obj, "modified") {
        rows.push(("Modified", mod_ts.to_owned()));
    }
    if let Some(sev) = obj.get("severity").and_then(Value::as_array) {
        let parts: Vec<String> = sev
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|s| {
                let kind = str_field(s, "type").unwrap_or("severity");
                let score = str_field(s, "score")?;
                Some(format!("{kind}: {score}"))
            })
            .collect();
        if !parts.is_empty() {
            rows.push(("Severity", parts.join("; ")));
        }
    }
    push_kv_block(&mut out, &rows, is_md);

    // Correlated relational affected table: one row per (package, ecosystem, range, introduced, fixed/last_affected).
    if let Some(affected) = obj.get("affected").and_then(Value::as_array) {
        let mut affected_rows: Vec<(String, String, String, String, String)> = Vec::new();
        for entry in affected.iter().filter_map(Value::as_object) {
            let pkg_obj = entry.get("package").and_then(Value::as_object);
            let pkg_name = pkg_obj
                .and_then(|p| str_field(p, "name"))
                .unwrap_or("(unknown)");
            let ecosystem = pkg_obj
                .and_then(|p| str_field(p, "ecosystem"))
                .unwrap_or("(unknown)");
            let ranges = entry.get("ranges").and_then(Value::as_array);
            let mut emitted_for_entry = false;
            if let Some(ranges) = ranges {
                for range in ranges.iter().filter_map(Value::as_object) {
                    let rtype = str_field(range, "type").unwrap_or("RANGE");
                    let events = range.get("events").and_then(Value::as_array);
                    let mut introduced: Vec<&str> = Vec::new();
                    let mut resolved: Vec<String> = Vec::new();
                    if let Some(events) = events {
                        for ev in events.iter().filter_map(Value::as_object) {
                            if let Some(v) = str_field(ev, "introduced") {
                                introduced.push(v);
                            }
                            if let Some(v) = str_field(ev, "fixed") {
                                resolved.push(format!("fixed: {v}"));
                            }
                            if let Some(v) = str_field(ev, "last_affected") {
                                resolved.push(format!("last_affected: {v}"));
                            }
                            if let Some(v) = str_field(ev, "limit") {
                                resolved.push(format!("limit: {v}"));
                            }
                        }
                    }
                    affected_rows.push((
                        pkg_name.to_owned(),
                        ecosystem.to_owned(),
                        rtype.to_owned(),
                        if introduced.is_empty() {
                            "-".to_owned()
                        } else {
                            introduced.join(", ")
                        },
                        if resolved.is_empty() {
                            "(unfixed)".to_owned()
                        } else {
                            resolved.join(", ")
                        },
                    ));
                    emitted_for_entry = true;
                }
            }
            if !emitted_for_entry {
                let versions = entry
                    .get("versions")
                    .and_then(Value::as_array)
                    .map(|vs| {
                        let list: Vec<&str> = vs.iter().take(6).filter_map(Value::as_str).collect();
                        if vs.len() > 6 {
                            format!("{}, ... (+{} more)", list.join(", "), vs.len() - 6)
                        } else {
                            list.join(", ")
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "-".to_owned());
                affected_rows.push((
                    pkg_name.to_owned(),
                    ecosystem.to_owned(),
                    "VERSIONS".to_owned(),
                    versions,
                    "-".to_owned(),
                ));
            }
        }
        if !affected_rows.is_empty() {
            if is_md {
                out.push_str("\n## Affected Packages & Ranges\n\n");
                out.push_str(
                    "| Package | Ecosystem | Range | Introduced | Fixed / Last Affected |\n",
                );
                out.push_str("| --- | --- | --- | --- | --- |\n");
                for (pkg, eco, rtype, intro, fixed) in &affected_rows {
                    out.push_str(&format!(
                        "| {} | {} | {} | {} | {} |\n",
                        esc_cell(pkg),
                        esc_cell(eco),
                        esc_cell(rtype),
                        esc_cell(intro),
                        esc_cell(fixed),
                    ));
                }
            } else {
                out.push_str("\n[Affected Packages & Ranges]\n");
                for (pkg, eco, rtype, intro, fixed) in &affected_rows {
                    out.push_str(&format!(
                        "{pkg} ({eco}, {rtype}): introduced={intro}; {fixed}\n"
                    ));
                }
            }
        }
    }

    if let Some(details) = str_field(obj, "details") {
        if is_md {
            out.push_str("\n## Details\n\n");
        } else {
            out.push_str("\n[Details]\n");
        }
        out.push_str(details);
        out.push('\n');
    }

    if let Some(refs) = obj.get("references").and_then(Value::as_array) {
        let links: Vec<String> = refs
            .iter()
            .filter_map(Value::as_object)
            .take(16)
            .filter_map(|r| {
                let u = str_field(r, "url")?;
                let kind = str_field(r, "type").unwrap_or("REFERENCE");
                Some(if is_md {
                    format!("- [{kind}]({u})")
                } else {
                    format!("- {kind}: {u}")
                })
            })
            .collect();
        if !links.is_empty() {
            if is_md {
                out.push_str("\n## References\n\n");
            } else {
                out.push_str("\n[References]\n");
            }
            out.push_str(&links.join("\n"));
            out.push('\n');
        }
    }

    Some((Some(title), out.trim_end().to_owned()))
}

fn format_npm(val: &Value, is_md: bool) -> Option<(Option<String>, String)> {
    let obj = val.as_object()?;
    let name = str_field(obj, "name")?;
    let version = str_field(obj, "version").unwrap_or("latest");
    let heading = format!("{name}@{version}");

    let mut out = String::new();
    if is_md {
        out.push_str(&format!("# {heading}\n\n"));
    } else {
        out.push_str(&format!("{heading}\n\n"));
    }
    if let Some(dep) = str_field(obj, "deprecated") {
        let banner = format!("DEPRECATED: {dep}");
        if is_md {
            out.push_str(&format!("**{banner}**\n\n"));
        } else {
            out.push_str(&format!("{banner}\n\n"));
        }
    }
    if let Some(desc) = str_field(obj, "description") {
        out.push_str(desc);
        out.push_str("\n\n");
    }

    let mut rows: Vec<(&str, String)> = Vec::new();
    rows.push(("Package", name.to_owned()));
    rows.push(("Latest version", version.to_owned()));
    if let Some(lic) = obj.get("license").and_then(|v| {
        v.as_str().map(str::to_owned).or_else(|| {
            v.as_object()
                .and_then(|m| str_field(m, "type").map(str::to_owned))
        })
    }) {
        rows.push(("License", lic));
    }
    if let Some(homepage) = str_field(obj, "homepage") {
        rows.push(("Homepage", homepage.to_owned()));
    }
    if let Some(repo) = obj.get("repository").and_then(|v| {
        v.as_str().map(str::to_owned).or_else(|| {
            v.as_object()
                .and_then(|m| str_field(m, "url").map(str::to_owned))
        })
    }) {
        rows.push(("Repository", repo));
    }
    if let Some(engines) = obj.get("engines").and_then(Value::as_object) {
        let list: Vec<String> = engines
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|val| format!("{k}: {val}")))
            .collect();
        if !list.is_empty() {
            rows.push(("Engines", list.join(", ")));
        }
    }
    push_kv_block(&mut out, &rows, is_md);

    for (heading_label, key) in [
        ("Dependencies", "dependencies"),
        ("Peer Dependencies", "peerDependencies"),
    ] {
        if let Some(deps) = obj.get(key).and_then(Value::as_object) {
            if !deps.is_empty() {
                if is_md {
                    out.push_str(&format!("\n## {heading_label} ({})\n\n", deps.len()));
                } else {
                    out.push_str(&format!("\n[{heading_label} ({})]\n", deps.len()));
                }
                for (pkg, range) in deps.iter().take(24) {
                    if let Some(r) = range.as_str() {
                        out.push_str(&format!("- {pkg}: {r}\n"));
                    }
                }
                if deps.len() > 24 {
                    out.push_str(&format!("- ... (+{} more)\n", deps.len() - 24));
                }
            }
        }
    }

    out.push_str("\nNote: npm registry `/latest` metadata omits page README prose; inspect homepage/repository links or re-fetch with literal HTML for rendered page text.\n");
    Some((Some(heading), out.trim_end().to_owned()))
}

fn push_kv_block(out: &mut String, rows: &[(&str, String)], is_md: bool) {
    if rows.is_empty() {
        return;
    }
    if is_md {
        out.push_str("| Field | Value |\n| --- | --- |\n");
        for (k, v) in rows {
            out.push_str(&format!("| {} | {} |\n", esc_cell(k), esc_cell(v)));
        }
    } else {
        for (k, v) in rows {
            out.push_str(&format!("{k}: {v}\n"));
        }
    }
}

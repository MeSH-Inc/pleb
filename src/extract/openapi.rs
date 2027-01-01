use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};

use super::json::{Object, Value};

use super::data::{escape_md_cell, BoundedWriter};
use super::{
    focus, strip_concealed_unicode, AppliedSelection, ExtractOptions, ExtractionScope,
    OutputFormat, ProjectionUnitStart,
};

pub(super) const MAX_OPENAPI_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_REF_DEPTH: usize = 4;
const MAX_JSON_POINTER_BYTES: usize = 4096;
const MAX_INDEX_OPERATIONS: usize = 24;
const MAX_SCHEMA_DEPTH: usize = 3;
const MAX_SCHEMA_FIELDS: usize = 8;
const METHODS: [&str; 8] = [
    "get", "post", "put", "patch", "delete", "head", "options", "trace",
];

#[derive(Clone, Copy)]
pub(super) enum Selection<'a> {
    None,
    Section(&'a String),
    Sections(&'a [String]),
    Outline,
}

impl<'a> Selection<'a> {
    pub(super) fn from_options(options: &'a ExtractOptions) -> Self {
        if options.format != OutputFormat::Markdown
            || options.focus.is_some()
            || options.find.is_some()
        {
            return Self::None;
        }
        if options.outline && options.scope != ExtractionScope::Full {
            Self::Outline
        } else {
            match options.sections.as_slice() {
                [] => Self::None,
                [selector] => Self::Section(selector),
                selectors => Self::Sections(selectors),
            }
        }
    }
}

#[derive(Clone)]
enum Unit<'a> {
    Title(&'a str),
    Operations,
    UnresolvedPaths,
    Operation(&'a Operation<'a>),
    Schemas(&'a Object<'a>),
}

impl Unit<'_> {
    fn heading(&self) -> (String, u8) {
        let (label, level) = match self {
            Self::Title(title) => (*title, 1),
            Self::Operations => ("Operations", 2),
            Self::UnresolvedPaths => ("Unresolved Paths", 2),
            Self::Schemas(_) => ("Schemas", 2),
            Self::Operation(operation) => return (operation.heading(), 2),
        };
        (label.to_owned(), level)
    }
}

pub(super) struct Specification<'a> {
    root: &'a Value<'a>,
    paths: &'a Object<'a>,
    version: &'a str,
    swagger: bool,
}

impl<'a> Specification<'a> {
    pub(super) fn detect(root: &'a Value<'a>) -> Option<Self> {
        let paths = root.get("paths")?.as_object()?;
        let (version, swagger) = if let Some(version) = root["openapi"].as_str().filter(|version| {
            version.strip_prefix("3.").is_some_and(|release| {
                release.split_once('.').is_some_and(|(minor, patch)| {
                    let patch_core = patch.split(['-', '+']).next().unwrap_or(patch);
                    [minor, patch_core].iter().all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
            })
        }) {
            (version, false)
        } else {
            (
                root["swagger"]
                    .as_str()
                    .filter(|version| *version == "2.0")?,
                true,
            )
        };
        Some(Self {
            root,
            paths,
            version,
            swagger,
        })
    }

    pub(super) fn title(&self) -> Option<&'a str> {
        self.root["info"]["title"]
            .as_str()
            .map(str::trim)
            .filter(|title| !title.is_empty())
    }

    pub(super) fn render(
        &self,
        writer: &mut BoundedWriter,
        options: &ExtractOptions,
        selection: Selection<'_>,
    ) -> (AppliedSelection, Option<String>, Vec<ProjectionUnitStart>) {
        let mut operations = Vec::new();
        let mut unresolved = Vec::new();
        for (path, item) in self.paths.iter().filter(|(path, _)| path.starts_with('/')) {
            match self.resolve(item, &[]) {
                Ok(item) => operations.extend(METHODS.into_iter().filter_map(|method| {
                    let detail = item.get(method).filter(|detail| detail.is_object())?;
                    Some(Operation {
                        method,
                        path,
                        item,
                        detail,
                    })
                })),
                Err(reason) => unresolved.push((path.as_ref(), reason)),
            }
        }
        let warning = unresolved.first().map(|(path, reason)| {
            let mut path = clipped(&Clipping::default(), path, 120);
            strip_concealed_unicode(&mut path);
            format!(
                "skipped {} unresolved Path Item reference(s), including {path:?} ({reason})",
                unresolved.len(),
            )
        });

        let title = self.title().unwrap_or("OpenAPI Specification");
        let schemas = if self.swagger {
            &self.root["definitions"]
        } else {
            &self.root["components"]["schemas"]
        };
        let schemas = schemas.as_object().filter(|schemas| !schemas.is_empty());
        let mut output = Projection {
            writer,
            pending_blank: false,
            clipping: Clipping::default(),
            markdown: options.format == OutputFormat::Markdown,
            sanitize: options.scope != ExtractionScope::Full,
            outline: matches!(selection, Selection::Outline).then(Outline::default),
        };

        let units = [Unit::Title(title), Unit::Operations]
            .into_iter()
            .chain((!unresolved.is_empty()).then_some(Unit::UnresolvedPaths))
            .chain(operations.iter().map(Unit::Operation))
            .chain(schemas.map(Unit::Schemas));
        let selectors = match selection {
            Selection::Section(selector) => std::slice::from_ref(selector),
            Selection::Sections(selectors) => selectors,
            Selection::None | Selection::Outline => &[],
        };
        let (membership, mut matches, _) = if selectors.is_empty() {
            (Vec::new(), Vec::new(), None)
        } else {
            focus::select_sections(
                units.clone().map(|unit| {
                    let (label, level) = unit.heading();
                    let (mut label, _) = escape_md_cell(&label, label.len().max(1));
                    if output.sanitize {
                        strip_concealed_unicode(&mut label);
                    }
                    (label, level)
                }),
                selectors,
                false,
            )
        };
        let mut spans = Vec::new();
        for (index, unit) in units.enumerate() {
            let mask = membership.get(index).copied().unwrap_or(u16::MAX);
            if mask == 0 {
                continue;
            }
            let omissions_before = output.writer.omission_count();
            let start = output.writer.len();
            let first_boundary = spans.len();
            if output.omit_if_full() {
                focus::account_section(&mut matches, mask, 0..0, true);
                continue;
            }
            let boundary = (output.markdown
                && output.outline.is_none()
                && matches!(selection, Selection::None))
            .then(|| {
                let (mut heading, _) = unit.heading();
                let mut alignment_key = match &unit {
                    Unit::Title(_) => "overview".to_owned(),
                    Unit::Operations => "index".to_owned(),
                    Unit::UnresolvedPaths => "unresolved_paths".to_owned(),
                    Unit::Operation(operation) => format!("op:{}", operation.heading()),
                    Unit::Schemas(_) => "schemas".to_owned(),
                };
                if output.sanitize {
                    strip_concealed_unicode(&mut heading);
                    strip_concealed_unicode(&mut alignment_key);
                }
                ProjectionUnitStart {
                    byte_start: start,
                    heading,
                    alignment_key,
                }
            });
            match unit {
                Unit::Title(title) => {
                    output.heading(1, title);
                    self.metadata(&mut output);
                }
                Unit::Operations => {
                    output.heading(2, "Operations");
                    output.table(["Method", "Path", "Operation ID", "Summary", "Tags"]);
                    for operation in operations.iter().take(MAX_INDEX_OPERATIONS) {
                        if output.omit_if_full() {
                            break;
                        }
                        let detail = operation.detail;
                        output.row([
                            &operation.method.to_ascii_uppercase(),
                            operation.path,
                            text(&detail["operationId"]),
                            &clipped(&output.clipping, text(&detail["summary"]), 100),
                            &strings(&output.clipping, &detail["tags"]).join(", "),
                        ]);
                    }
                    if operations.len() > MAX_INDEX_OPERATIONS {
                        output.line("");
                        output.line("Additional operations appear in the sections below.");
                    }
                }
                Unit::UnresolvedPaths => {
                    output.heading(2, "Unresolved Paths");
                    output.table(["Path", "Reason"]);
                    for (path, reason) in &unresolved {
                        if output.omit_if_full() {
                            break;
                        }
                        output.row([path, reason]);
                    }
                }
                Unit::Operation(operation) => self.operation(&mut output, operation),
                Unit::Schemas(schemas) => {
                    output.heading(2, "Schemas");
                    for (name, schema) in schemas {
                        if output.omit_if_full() {
                            break;
                        }
                        let schema_start = output.writer.len();
                        output.bullet(
                            &clipped(&output.clipping, name, 100),
                            &self.named_shape(&output.clipping, schema),
                        );
                        if boundary.is_some() && output.writer.len() > schema_start {
                            let mut heading = name.to_string();
                            let mut alignment_key = format!("schema:{name}");
                            if output.sanitize {
                                strip_concealed_unicode(&mut heading);
                                strip_concealed_unicode(&mut alignment_key);
                            }
                            spans.push(ProjectionUnitStart {
                                byte_start: schema_start,
                                heading,
                                alignment_key,
                            });
                        }
                    }
                }
            }
            if output.outline.is_none() {
                output
                    .writer
                    .record_structural_omissions(output.clipping.omissions.take());
            }
            if let Some(boundary) = boundary.filter(|_| output.writer.len() > start) {
                spans.insert(first_boundary, boundary);
            }
            let unit_truncated = output.writer.omission_count() > omissions_before;
            focus::account_section(
                &mut matches,
                mask,
                output.writer.section_range_since(start),
                unit_truncated,
            );
        }
        let applied = match selection {
            Selection::Section(_) => {
                let section = matches.remove(0);
                AppliedSelection::SingleSection {
                    matched: section.matched,
                    warning: section.warning,
                }
            }
            Selection::Sections(_) => AppliedSelection::MultiSection(matches),
            Selection::Outline => {
                if let Some(outline) = output.outline {
                    outline.write(output.writer);
                }
                AppliedSelection::Outline
            }
            Selection::None => AppliedSelection::None,
        };
        (applied, warning, spans)
    }

    fn metadata(&self, output: &mut Projection<'_>) {
        let kind = if self.swagger { "Swagger" } else { "OpenAPI" };
        output.bullet("Spec", &format!("{kind} {}", self.version));
        output.bullet("Version", text(&self.root["info"]["version"]));

        let schemes = if self.swagger {
            let host = text(&self.root["host"]);
            let base_path = self.root["basePath"].as_str().unwrap_or("/");
            let protocols = strings(&output.clipping, &self.root["schemes"]);
            let base = if host.is_empty() {
                base_path.to_owned()
            } else if protocols.is_empty() {
                format!("//{host}{base_path}")
            } else {
                protocols
                    .iter()
                    .map(|protocol| format!("{protocol}://{host}{base_path}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            output.bullet("Base URL", &base);
            &self.root["securityDefinitions"]
        } else {
            let servers = preview(
                &output.clipping,
                items(&self.root["servers"])
                    .filter_map(|server| server["url"].as_str())
                    .map(|url| clipped(&output.clipping, url, 180)),
                8,
            );
            output.bullet("Servers", &servers.join(", "));
            &self.root["components"]["securitySchemes"]
        };
        let auth = preview(
            &output.clipping,
            entries(schemes).map(|(name, scheme)| {
                let kind = self.resolve(scheme, &[]).map_or_else(
                    |reason| reference_label(&output.clipping, text(&scheme["$ref"]), reason),
                    |scheme| {
                        let flows = preview(
                            &output.clipping,
                            entries(&scheme["flows"])
                                .map(|(flow, _)| clipped(&output.clipping, flow, 60)),
                            8,
                        )
                        .join(", ");
                        [
                            text(&scheme["type"]),
                            text(&scheme["scheme"]),
                            text(&scheme["flow"]),
                            &flows,
                        ]
                        .into_iter()
                        .filter(|value| !value.is_empty())
                        .map(|value| clipped(&output.clipping, value, 80))
                        .collect::<Vec<_>>()
                        .join(", ")
                    },
                );
                format!("{} ({kind})", clipped(&output.clipping, name, 80))
            }),
            8,
        );
        output.bullet("Auth", &auth.join(", "));
        output.description(text(&self.root["info"]["description"]));
    }

    fn operation(&self, output: &mut Projection<'_>, operation: &Operation<'a>) {
        let detail = operation.detail;
        output.heading(2, &operation.heading());
        output.bullet("Operation ID", text(&detail["operationId"]));
        output.bullet(
            "Tags",
            &strings(&output.clipping, &detail["tags"]).join(", "),
        );
        if detail["deprecated"].as_bool() == Some(true) {
            output.bullet("Deprecated", "yes");
        }
        let security = detail.get("security").or_else(|| {
            self.root
                .get("security")
                .filter(|value| items(value).next().is_some())
        });
        if let Some(security) = security.filter(|value| value.as_array().is_some()) {
            let alternatives = preview(
                &output.clipping,
                items(security)
                    .filter(|value| value.is_object())
                    .map(|requirement| {
                        let schemes = preview(
                            &output.clipping,
                            entries(requirement).map(|(scheme, scopes)| {
                                let scopes = strings(&output.clipping, scopes);
                                let scheme = clipped(&output.clipping, scheme, 80);
                                if scopes.is_empty() {
                                    scheme
                                } else {
                                    format!("{scheme} ({})", scopes.join(", "))
                                }
                            }),
                            8,
                        );
                        if schemes.is_empty() {
                            "anonymous".to_owned()
                        } else {
                            schemes.join(" + ")
                        }
                    }),
                8,
            );
            let requirements = alternatives.join(" or ");
            output.bullet(
                "Security",
                if requirements.is_empty() {
                    "none"
                } else {
                    &requirements
                },
            );
        }
        let summary = text(&detail["summary"]);
        let description = text(&detail["description"]);
        output.bullet("Summary", summary);
        if !description.trim().eq_ignore_ascii_case(summary.trim()) {
            output.description(description);
        }

        let mut parameters = BTreeMap::new();
        let mut unresolved = Vec::new();
        for parameter in items(&operation.item["parameters"]).chain(items(&detail["parameters"])) {
            match self.resolve(parameter, &[]) {
                Ok(parameter) => {
                    if let (Some(name), Some(location)) =
                        (parameter["name"].as_str(), parameter["in"].as_str())
                    {
                        parameters.insert((name, location), parameter);
                    }
                }
                Err(reason) => unresolved.push((text(&parameter["$ref"]), reason)),
            }
        }

        let ordinary = parameters.iter().filter(|((_, location), _)| {
            !self.swagger || !matches!(*location, "body" | "formData")
        });
        if ordinary.clone().next().is_some() || !unresolved.is_empty() {
            output.label("Parameters");
            output.table(["Name", "In", "Required", "Type / Schema", "Description"]);
            for (&(name, location), parameter) in ordinary {
                if output.omit_if_full() {
                    break;
                }
                output.row([
                    name,
                    location,
                    required(parameter["required"].as_bool() == Some(true) || location == "path"),
                    &self.parameter_shape(
                        &output.clipping,
                        parameter.get("schema").unwrap_or(parameter),
                    ),
                    &clipped(&output.clipping, text(&parameter["description"]), 140),
                ]);
            }
            for (reference, reason) in unresolved {
                if output.omit_if_full() {
                    break;
                }
                output.row([
                    &reference_label(&output.clipping, reference, reason),
                    "",
                    "",
                    "",
                    "",
                ]);
            }
        }

        if self.swagger {
            let media = media_types(&output.clipping, self.root, detail, "consumes");
            let bodies = parameters
                .iter()
                .filter(|((_, location), _)| *location == "body");
            let forms = parameters
                .iter()
                .filter(|((_, location), _)| *location == "formData");
            if bodies.clone().next().is_some() || forms.clone().next().is_some() {
                output.label("Request Body");
                output.table(["Required", "Content-Type", "Schema"]);
                for (_, parameter) in bodies {
                    if output.omit_if_full() {
                        break;
                    }
                    output.row([
                        required(parameter["required"].as_bool() == Some(true)),
                        &media,
                        &self.named_shape(&output.clipping, &parameter["schema"]),
                    ]);
                }
                if forms.clone().next().is_some() {
                    let any_required = forms
                        .clone()
                        .any(|(_, parameter)| parameter["required"].as_bool() == Some(true));
                    let fields = preview(
                        &output.clipping,
                        forms.map(|(&(name, _), parameter)| {
                            field(
                                &output.clipping,
                                name,
                                parameter["required"].as_bool() == Some(true),
                                &self.shape(&output.clipping, parameter, 1, &[]),
                            )
                        }),
                        MAX_SCHEMA_FIELDS,
                    );
                    output.row([
                        required(any_required),
                        &media,
                        &format!("{{{}}}", fields.join(", ")),
                    ]);
                }
            }
        } else if let Some(body) = detail.get("requestBody") {
            output.label("Request Body");
            output.table(["Required", "Content-Type", "Schema"]);
            match self.resolve(body, &[]) {
                Ok(body) => {
                    for (media, content) in entries(&body["content"]) {
                        if output.omit_if_full() {
                            break;
                        }
                        output.row([
                            required(body["required"].as_bool() == Some(true)),
                            media,
                            &self.named_shape(&output.clipping, &content["schema"]),
                        ]);
                    }
                }
                Err(reason) => output.row([
                    "",
                    "",
                    &reference_label(&output.clipping, text(&body["$ref"]), reason),
                ]),
            }
        }

        if let Some(responses) = detail["responses"]
            .as_object()
            .filter(|responses| !responses.is_empty())
        {
            output.label("Responses");
            output.table(["Status", "Description", "Content-Type", "Schema"]);
            let swagger_media = media_types(&output.clipping, self.root, detail, "produces");
            for (status, response) in responses {
                if output.omit_if_full() {
                    break;
                }
                let response = match self.resolve(response, &[]) {
                    Ok(response) => response,
                    Err(reason) => {
                        output.row([
                            status,
                            &reference_label(&output.clipping, text(&response["$ref"]), reason),
                            "",
                            "",
                        ]);
                        continue;
                    }
                };
                let description = clipped(&output.clipping, text(&response["description"]), 180);
                let schema = &response["schema"];
                if self.swagger {
                    let media = if schema.is_null() { "" } else { &swagger_media };
                    output.row([
                        status,
                        &description,
                        media,
                        &self.shape(&output.clipping, schema, 0, &[]),
                    ]);
                } else if entries(&response["content"]).next().is_none() {
                    output.row([status, &description, "", ""]);
                } else {
                    for (media, content) in entries(&response["content"]) {
                        if output.omit_if_full() {
                            break;
                        }
                        output.row([
                            status,
                            &description,
                            media,
                            &self.shape(&output.clipping, &content["schema"], 0, &[]),
                        ]);
                    }
                }
            }
        }
    }

    fn resolve(
        &self,
        mut value: &'a Value<'a>,
        ancestors: &[&Value],
    ) -> Result<&'a Value<'a>, &'static str> {
        let mut visited = Vec::new();
        while let Some(reference) = value["$ref"].as_str() {
            if visited.len() == MAX_REF_DEPTH {
                return Err("ref depth limit");
            }
            let Some(pointer) = reference
                .strip_prefix('#')
                .filter(|pointer| pointer.starts_with('/'))
            else {
                return Err("external ref");
            };
            let target = resolve_json_pointer(self.root, pointer).ok_or("unresolved ref")?;
            if std::ptr::eq(target, value)
                || visited
                    .iter()
                    .chain(ancestors)
                    .any(|&seen| std::ptr::eq(target, seen))
            {
                return Err("cyclic ref");
            }
            visited.push(value);
            value = target;
        }
        Ok(value)
    }

    fn parameter_shape(&self, clipping: &Clipping, schema: &'a Value<'a>) -> String {
        if schema["$ref"].as_str().is_some() {
            if let Ok(target) = self.resolve(schema, &[]) {
                if target.get("enum").is_some() || target.get("default").is_some() {
                    return self.shape(clipping, target, 0, &[]);
                }
            }
        }
        self.shape(clipping, schema, 0, &[])
    }

    fn named_shape(&self, clipping: &Clipping, schema: &'a Value<'a>) -> String {
        if let Some(reference) = schema["$ref"].as_str() {
            return match self.resolve(schema, &[]) {
                Ok(target) if target["properties"].is_object() => {
                    format!(
                        "{} {}",
                        reference_name(clipping, reference),
                        self.shape(clipping, target, 0, &[])
                    )
                }
                Ok(_) => reference_name(clipping, reference),
                Err(reason) => reference_label(clipping, reference, reason),
            };
        }
        self.shape(clipping, schema, 0, &[])
    }

    fn shape(
        &self,
        clipping: &Clipping,
        schema: &'a Value<'a>,
        depth: usize,
        ancestors: &[&'a Value<'a>],
    ) -> String {
        if let Some(reference) = schema["$ref"].as_str() {
            return match self.resolve(schema, ancestors) {
                Ok(_) => reference_name(clipping, reference),
                Err(reason) => reference_label(clipping, reference, reason),
            };
        }
        if schema.is_null() {
            return String::new();
        }
        if let Some(allowed) = schema.as_bool() {
            return if allowed { "any" } else { "never" }.to_owned();
        }
        if ancestors.is_empty() {
            let key = (std::ptr::from_ref(schema) as usize, depth);
            if let Some((cached, omissions)) = clipping.shape_cache.borrow().get(&key) {
                clipping
                    .omissions
                    .set(clipping.omissions.get() + *omissions);
                return cached.clone();
            }
            let before = clipping.omissions.get();
            let rendered = self.shape_uncached(clipping, schema, depth, ancestors);
            let delta = clipping.omissions.get().saturating_sub(before);
            clipping
                .shape_cache
                .borrow_mut()
                .insert(key, (rendered.clone(), delta));
            return rendered;
        }
        self.shape_uncached(clipping, schema, depth, ancestors)
    }

    fn shape_uncached(
        &self,
        clipping: &Clipping,
        schema: &'a Value<'a>,
        depth: usize,
        ancestors: &[&'a Value<'a>],
    ) -> String {
        let kind = text(&schema["type"]);
        let format = clipped(clipping, text(&schema["format"]), 60);
        if depth >= MAX_SCHEMA_DEPTH {
            if depth_truncates_schema(schema) {
                clipping.omissions.set(clipping.omissions.get() + 1);
            }
            return if kind.is_empty() {
                "…".to_owned()
            } else {
                clipped(clipping, kind, 60)
            };
        }

        let mut lineage = ancestors.to_vec();
        lineage.push(schema);
        let has_type = |kind| items(&schema["type"]).any(|value| value.as_str() == Some(kind));
        let nullable = if schema["nullable"].as_bool() == Some(true) || has_type("null") {
            " | null"
        } else {
            ""
        };
        if kind == "array" || has_type("array") || schema["items"].is_object() {
            let element = self.shape(clipping, &schema["items"], depth + 1, &lineage);
            let element = if element.is_empty() { "any" } else { &element };
            return format!("{element}[]{nullable}");
        }
        if let Some(properties) = schema["properties"].as_object() {
            let fields = preview(
                clipping,
                properties.iter().map(|(name, property)| {
                    let required =
                        items(&schema["required"]).any(|value| value.as_str() == Some(name));
                    field(
                        clipping,
                        name,
                        required,
                        &self.shape(clipping, property, depth + 1, &lineage),
                    )
                }),
                MAX_SCHEMA_FIELDS,
            );
            return format!("{{{}}}{nullable}", fields.join(", "));
        }
        if schema["additionalProperties"].is_object() {
            let val = self.shape(
                clipping,
                &schema["additionalProperties"],
                depth + 1,
                &lineage,
            );
            let val = if val.is_empty() { "any" } else { &val };
            return format!("map<string, {val}>{nullable}");
        }
        for (keyword, separator) in [("allOf", " & "), ("oneOf", " | "), ("anyOf", " | ")] {
            let alternatives = preview(
                clipping,
                items(&schema[keyword])
                    .map(|schema| self.shape(clipping, schema, depth + 1, &lineage)),
                MAX_SCHEMA_FIELDS,
            );
            if !alternatives.is_empty() {
                return alternatives.join(separator);
            }
        }

        let types = strings(clipping, &schema["type"]).join(" | ");
        let kind = if !kind.is_empty() {
            clipped(clipping, kind, 60)
        } else if !types.is_empty() {
            types
        } else {
            "any".to_owned()
        };
        let values = preview(
            clipping,
            items(&schema["enum"]).map(|value| literal(clipping, value)),
            MAX_SCHEMA_FIELDS,
        );
        if depth > 0 && !values.is_empty() {
            return format!("enum({})", values.join("|"));
        }
        let mut constraints = Vec::new();
        if !format.is_empty() {
            if depth > 0 && matches!(format.as_str(), "int32" | "int64") {
                return format;
            }
            constraints.push(format);
        }
        if !values.is_empty() {
            constraints.push(format!("enum: {}", values.join(", ")));
        }
        if let Some(default) = schema.get("default") {
            constraints.push(format!("default: {}", literal(clipping, default)));
        }
        if constraints.is_empty() {
            kind
        } else {
            format!("{kind} ({})", constraints.join("; "))
        }
    }
}

struct Operation<'a> {
    method: &'static str,
    path: &'a str,
    item: &'a Value<'a>,
    detail: &'a Value<'a>,
}

impl Operation<'_> {
    fn heading(&self) -> String {
        format!("{} {}", self.method.to_ascii_uppercase(), self.path)
    }
}

/// Count the rendered bytes of each heading subtree while retaining only outline entries.
/// The title is the sole level-one heading, and all other headings are its direct children.
#[derive(Default)]
struct Outline {
    title: String,
    title_bytes: usize,
    section: String,
    section_bytes: usize,
    pending_blank_lines: usize,
    has_body: bool,
    entries: Vec<String>,
    entries_bytes: usize,
    omitted: bool,
}

impl Outline {
    fn heading(&mut self, level: usize, title: String) {
        self.finish_section();
        if level == 1 {
            self.title.clone_from(&title);
        }
        self.section_bytes = level + 1 + title.len();
        self.section = title;
        self.pending_blank_lines = 0;
        self.has_body = false;
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            self.pending_blank_lines += 1;
        } else {
            self.section_bytes += line.len()
                + if self.has_body {
                    1 + self.pending_blank_lines
                } else {
                    2
                };
            self.pending_blank_lines = 0;
            self.has_body = true;
        }
    }

    fn finish_section(&mut self) {
        if self.section_bytes == 0 {
            return;
        }
        if self.title_bytes != 0 {
            self.title_bytes += 2;
            if self.entries_bytes < MAX_OPENAPI_OUTPUT_BYTES {
                let entry = format!(
                    "  - ## {} ({}) [#{}]",
                    self.section,
                    focus::format_byte_size(self.section_bytes),
                    self.entries.len() + 2
                );
                self.entries_bytes += entry.len() + 1;
                self.entries.push(entry);
            } else {
                self.omitted = true;
            }
        }
        self.title_bytes += self.section_bytes;
    }

    fn write(mut self, writer: &mut BoundedWriter) {
        self.finish_section();
        writer.push_complete_line(&format!(
            "- # {} ({}) [#1]",
            self.title,
            focus::format_byte_size(self.title_bytes)
        ));
        for entry in self.entries {
            writer.push_complete_line(&entry);
            if writer.is_full() {
                break;
            }
        }
        if self.omitted {
            writer.mark_truncated();
        }
    }
}

struct Projection<'a> {
    writer: &'a mut BoundedWriter,
    pending_blank: bool,
    clipping: Clipping,
    markdown: bool,
    sanitize: bool,
    outline: Option<Outline>,
}

impl Projection<'_> {
    fn omit_if_full(&mut self) -> bool {
        let full = self.outline.is_none() && self.writer.is_full();
        if full {
            self.writer.mark_truncated();
        }
        full
    }

    fn line(&mut self, line: &str) {
        if let Some(outline) = &mut self.outline {
            outline.line(line);
        } else if line.trim().is_empty() {
            self.pending_blank = true;
        } else {
            let separator = if self.writer.len() == 0 {
                ""
            } else if self.pending_blank {
                "\n\n"
            } else {
                "\n"
            };
            self.writer.push_complete(separator, line);
            self.pending_blank = false;
        }
    }

    fn cell(&mut self, cell: &str, limit: usize) -> String {
        if self.outline.is_some() {
            let (mut cell, _) = escape_md_cell(cell, limit);
            strip_concealed_unicode(&mut cell);
            cell
        } else if self.markdown {
            let mut cell = self.writer.escape_md_cell(cell, limit);
            if self.sanitize {
                strip_concealed_unicode(&mut cell);
            }
            cell
        } else {
            self.writer.escape_text_cell(cell, limit)
        }
    }

    fn heading(&mut self, level: usize, title: &str) {
        let title = self.cell(title, 512);
        if let Some(outline) = &mut self.outline {
            outline.heading(level, title);
            return;
        }
        self.line("");
        if self.markdown {
            self.line(&format!("{} {title}", "#".repeat(level)));
        } else {
            self.line(&format!("[{title}]"));
        }
        self.line("");
    }

    fn label(&mut self, label: &str) {
        self.line("");
        if self.markdown {
            self.line(&format!("**{label}**"));
            self.line("");
        } else {
            self.line(label);
        }
    }

    fn bullet(&mut self, label: &str, value: &str) {
        if !value.is_empty() {
            let label = self.cell(label, 100);
            let value = self.cell(value, 512);
            self.line(&format!("- {label}: {value}"));
        }
    }

    fn description(&mut self, description: &str) {
        if !description.trim().is_empty() {
            self.line("");
            let description = self.cell(description, 320);
            self.line(&description);
        }
    }

    fn table<const COLUMNS: usize>(&mut self, headers: [&str; COLUMNS]) {
        self.row(headers);
        if self.markdown {
            self.row(["---"; COLUMNS]);
        }
    }

    fn row<const COLUMNS: usize>(&mut self, values: [&str; COLUMNS]) {
        let cells = values.map(|value| self.cell(value, 512));
        if self.markdown {
            self.line(&format!("| {} |", cells.join(" | ")));
        } else {
            self.line(&cells.join("\t"));
        }
    }
}

fn entries<'a>(value: &'a Value<'a>) -> impl Iterator<Item = (&'a str, &'a Value<'a>)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_ref(), value))
}

fn items<'a>(value: &'a Value<'a>) -> impl Iterator<Item = &'a Value<'a>> {
    value.as_array().into_iter().flatten()
}

fn text<'a>(value: &'a Value<'_>) -> &'a str {
    value.as_str().unwrap_or_default()
}

#[derive(Default)]
struct Clipping {
    omissions: Cell<usize>,
    shape_cache: RefCell<HashMap<(usize, usize), (String, usize)>>,
}

fn clipped(clipping: &Clipping, value: &str, characters: usize) -> String {
    if let Some((end, _)) = value.char_indices().nth(characters) {
        clipping.omissions.set(clipping.omissions.get() + 1);
        format!("{}…", &value[..end])
    } else {
        value.to_owned()
    }
}

fn depth_truncates_schema(schema: &Value) -> bool {
    let has_non_empty_array = |key| items(&schema[key]).next().is_some();
    let has_type_array = schema["type"].as_array().is_some() && has_non_empty_array("type");
    let is_nullable = schema["nullable"].as_bool() == Some(true)
        || items(&schema["type"]).any(|value| value.as_str() == Some("null"));
    let has_object_props = schema["properties"]
        .as_object()
        .is_some_and(|props| !props.is_empty());
    !text(&schema["format"]).is_empty()
        || is_nullable
        || schema["items"].is_object()
        || has_object_props
        || schema["additionalProperties"].is_object()
        || has_non_empty_array("allOf")
        || has_non_empty_array("oneOf")
        || has_non_empty_array("anyOf")
        || has_type_array
        || has_non_empty_array("enum")
        || schema.get("default").is_some()
}

fn preview(clipping: &Clipping, values: impl Iterator<Item = String>, limit: usize) -> Vec<String> {
    let mut values = values.take(limit + 1).collect::<Vec<_>>();
    if values.len() > limit {
        clipping.omissions.set(clipping.omissions.get() + 1);
        values[limit] = "…".to_owned();
    }
    values
}

fn strings(clipping: &Clipping, value: &Value) -> Vec<String> {
    preview(
        clipping,
        items(value)
            .filter_map(Value::as_str)
            .map(|value| clipped(clipping, value, 100)),
        8,
    )
}

fn literal(clipping: &Clipping, value: &Value) -> String {
    match value {
        Value::String(value) => clipped(clipping, value, 64),
        Value::Array(items) => {
            if !items.is_empty() {
                clipping.omissions.set(clipping.omissions.get() + 1);
            }
            "[…]".to_owned()
        }
        Value::Object(map) => {
            if !map.is_empty() {
                clipping.omissions.set(clipping.omissions.get() + 1);
            }
            "{…}".to_owned()
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_owned(),
        Value::Number(n) => n.to_string(),
        // Schema defaults and enum labels use normalized numbers, even for find.
        Value::RawNumber(raw) => raw
            .parse::<serde_json::Number>()
            .map_or_else(|_| raw.to_string(), |n| n.to_string()),
    }
}

fn media_types(clipping: &Clipping, root: &Value, operation: &Value, field: &str) -> String {
    strings(clipping, operation.get(field).unwrap_or(&root[field])).join(", ")
}

fn required(required: bool) -> &'static str {
    if required {
        "yes"
    } else {
        "no"
    }
}

fn field(clipping: &Clipping, name: &str, required: bool, shape: &str) -> String {
    let marker = if required { '*' } else { '?' };
    format!("{}{marker}: {shape}", clipped(clipping, name, 80))
}

fn resolve_json_pointer<'a>(mut current: &'a Value<'a>, pointer: &str) -> Option<&'a Value<'a>> {
    if pointer.len() > MAX_JSON_POINTER_BYTES {
        return None;
    }
    for raw_segment in pointer.strip_prefix('/')?.split('/') {
        let decoded = super::url::percent_decode(raw_segment).ok()?;
        let token = decoded.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(token.as_str())?,
            Value::Array(arr) => arr.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn reference_name(clipping: &Clipping, reference: &str) -> String {
    let name = reference.rsplit('/').next().unwrap_or(reference);
    if name.len() > MAX_JSON_POINTER_BYTES {
        return clipped(clipping, name, 100);
    }
    let decoded = super::url::percent_decode(name).unwrap_or_else(|_| name.into());
    clipped(
        clipping,
        &decoded.replace("~1", "/").replace("~0", "~"),
        100,
    )
}

fn reference_label(clipping: &Clipping, reference: &str, reason: &str) -> String {
    format!("{} ({reason})", reference_name(clipping, reference))
}

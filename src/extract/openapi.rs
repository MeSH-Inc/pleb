use std::collections::BTreeMap;

use serde_json::Value;

use super::data::BoundedWriter;
use super::OutputFormat;

pub(super) const MAX_OPENAPI_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_REF_DEPTH: usize = 4;
const MAX_INDEX_OPERATIONS: usize = 24;
const MAX_SCHEMA_DEPTH: usize = 3;
const MAX_SCHEMA_FIELDS: usize = 8;
const METHODS: [&str; 8] = [
    "get", "post", "put", "patch", "delete", "head", "options", "trace",
];

pub(super) struct Specification<'a> {
    root: &'a Value,
    paths: &'a serde_json::Map<String, Value>,
    version: &'a str,
    swagger: bool,
}

impl<'a> Specification<'a> {
    pub(super) fn detect(root: &'a Value) -> Option<Self> {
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

    fn operations(&self) -> impl Iterator<Item = Operation<'a>> + '_ {
        self.paths
            .iter()
            .filter(|(path, _)| path.starts_with('/'))
            .flat_map(|(path, item)| {
                let item = self.resolve(item, &[]).unwrap_or(item);
                METHODS.into_iter().filter_map(move |method| {
                    let detail = item.get(method).filter(|detail| detail.is_object())?;
                    Some(Operation {
                        method,
                        path,
                        item,
                        detail,
                    })
                })
            })
    }

    pub(super) fn render(&self, writer: &mut BoundedWriter, format: OutputFormat) {
        let mut output = Projection {
            writer,
            markdown: format == OutputFormat::Markdown,
        };
        output.heading(1, self.title().unwrap_or("OpenAPI Specification"));
        self.metadata(&mut output);
        output.heading(2, "Operations");
        output.table(["Method", "Path", "Operation ID", "Summary", "Tags"]);
        let mut operations = self.operations();
        for operation in operations.by_ref().take(MAX_INDEX_OPERATIONS) {
            let detail = operation.detail;
            output.row([
                &operation.method.to_ascii_uppercase(),
                operation.path,
                text(&detail["operationId"]),
                &clipped(text(&detail["summary"]), 100),
                &strings(&detail["tags"]).join(", "),
            ]);
        }
        if operations.next().is_some() {
            output.line("");
            output.line("Additional operations appear in the sections below.");
        }

        for operation in self.operations() {
            if output.writer.is_full() {
                return;
            }
            self.operation(&mut output, operation);
        }

        let schemas = if self.swagger {
            &self.root["definitions"]
        } else {
            &self.root["components"]["schemas"]
        };
        if let Some(schemas) = schemas.as_object().filter(|schemas| !schemas.is_empty()) {
            output.heading(2, "Schemas");
            for (name, schema) in schemas {
                if output.writer.is_full() {
                    break;
                }
                output.bullet(&clipped(name, 100), &self.named_shape(schema));
            }
        }
    }

    fn metadata(&self, output: &mut Projection<'_>) {
        let kind = if self.swagger { "Swagger" } else { "OpenAPI" };
        output.bullet("Spec", &format!("{kind} {}", self.version));
        output.bullet("Version", text(&self.root["info"]["version"]));

        let schemes = if self.swagger {
            let host = text(&self.root["host"]);
            let base_path = self.root["basePath"].as_str().unwrap_or("/");
            let protocols = strings(&self.root["schemes"]);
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
                items(&self.root["servers"])
                    .filter_map(|server| server["url"].as_str())
                    .map(|url| clipped(url, 180)),
                8,
            );
            output.bullet("Servers", &servers.join(", "));
            &self.root["components"]["securitySchemes"]
        };
        let auth = preview(
            entries(schemes).map(|(name, scheme)| {
                let kind = self.resolve(scheme, &[]).map_or_else(
                    |reason| reference_label(text(&scheme["$ref"]), reason),
                    |scheme| {
                        let flows = preview(
                            entries(&scheme["flows"]).map(|(flow, _)| clipped(flow, 60)),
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
                        .map(|value| clipped(value, 80))
                        .collect::<Vec<_>>()
                        .join(", ")
                    },
                );
                format!("{} ({kind})", clipped(name, 80))
            }),
            8,
        );
        output.bullet("Auth", &auth.join(", "));
        output.description(text(&self.root["info"]["description"]));
    }

    fn operation(&self, output: &mut Projection<'_>, operation: Operation<'a>) {
        let detail = operation.detail;
        output.heading(
            2,
            &format!(
                "{} {}",
                operation.method.to_ascii_uppercase(),
                operation.path
            ),
        );
        output.bullet("Operation ID", text(&detail["operationId"]));
        output.bullet("Tags", &strings(&detail["tags"]).join(", "));
        if detail["deprecated"].as_bool() == Some(true) {
            output.bullet("Deprecated", "yes");
        }
        if let Some(security) = detail.get("security").filter(|value| value.is_array()) {
            let alternatives = preview(
                items(security)
                    .filter(|value| value.is_object())
                    .map(|requirement| {
                        let schemes = preview(
                            entries(requirement).map(|(scheme, scopes)| {
                                let scopes = strings(scopes);
                                let scheme = clipped(scheme, 80);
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
                if output.writer.is_full() {
                    break;
                }
                output.row([
                    name,
                    location,
                    required(parameter["required"].as_bool() == Some(true) || location == "path"),
                    &self.parameter_shape(parameter.get("schema").unwrap_or(parameter)),
                    &clipped(text(&parameter["description"]), 140),
                ]);
            }
            for (reference, reason) in unresolved {
                if output.writer.is_full() {
                    break;
                }
                output.row([&reference_label(reference, reason), "", "", "", ""]);
            }
        }

        if self.swagger {
            let media = media_types(self.root, detail, "consumes");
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
                    if output.writer.is_full() {
                        break;
                    }
                    output.row([
                        required(parameter["required"].as_bool() == Some(true)),
                        &media,
                        &self.named_shape(&parameter["schema"]),
                    ]);
                }
                if forms.clone().next().is_some() {
                    let any_required = forms
                        .clone()
                        .any(|(_, parameter)| parameter["required"].as_bool() == Some(true));
                    let fields = preview(
                        forms.map(|(&(name, _), parameter)| {
                            field(
                                name,
                                parameter["required"].as_bool() == Some(true),
                                &self.shape(parameter, 1, &[]),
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
                        if output.writer.is_full() {
                            break;
                        }
                        output.row([
                            required(body["required"].as_bool() == Some(true)),
                            media,
                            &self.named_shape(&content["schema"]),
                        ]);
                    }
                }
                Err(reason) => output.row(["", "", &reference_label(text(&body["$ref"]), reason)]),
            }
        }

        if let Some(responses) = detail["responses"]
            .as_object()
            .filter(|responses| !responses.is_empty())
        {
            output.label("Responses");
            output.table(["Status", "Description", "Content-Type", "Schema"]);
            let swagger_media = media_types(self.root, detail, "produces");
            for (status, response) in responses {
                if output.writer.is_full() {
                    break;
                }
                let response = match self.resolve(response, &[]) {
                    Ok(response) => response,
                    Err(reason) => {
                        output.row([
                            status,
                            &reference_label(text(&response["$ref"]), reason),
                            "",
                            "",
                        ]);
                        continue;
                    }
                };
                let description = clipped(text(&response["description"]), 180);
                let schema = &response["schema"];
                if self.swagger {
                    let media = if schema.is_null() { "" } else { &swagger_media };
                    output.row([status, &description, media, &self.shape(schema, 0, &[])]);
                } else if entries(&response["content"]).next().is_none() {
                    output.row([status, &description, "", ""]);
                } else {
                    for (media, content) in entries(&response["content"]) {
                        if output.writer.is_full() {
                            break;
                        }
                        output.row([
                            status,
                            &description,
                            media,
                            &self.shape(&content["schema"], 0, &[]),
                        ]);
                    }
                }
            }
        }
    }

    fn resolve(
        &self,
        mut value: &'a Value,
        ancestors: &[&Value],
    ) -> Result<&'a Value, &'static str> {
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

    fn parameter_shape(&self, schema: &'a Value) -> String {
        if schema["$ref"].is_string() {
            if let Ok(target) = self.resolve(schema, &[]) {
                if target.get("enum").is_some() || target.get("default").is_some() {
                    return self.shape(target, 0, &[]);
                }
            }
        }
        self.shape(schema, 0, &[])
    }

    fn named_shape(&self, schema: &'a Value) -> String {
        if let Some(reference) = schema["$ref"].as_str() {
            return match self.resolve(schema, &[]) {
                Ok(target) if target["properties"].is_object() => {
                    format!(
                        "{} {}",
                        reference_name(reference),
                        self.shape(target, 0, &[])
                    )
                }
                Ok(_) => reference_name(reference),
                Err(reason) => reference_label(reference, reason),
            };
        }
        self.shape(schema, 0, &[])
    }

    fn shape(&self, schema: &'a Value, depth: usize, ancestors: &[&'a Value]) -> String {
        if let Some(reference) = schema["$ref"].as_str() {
            return match self.resolve(schema, ancestors) {
                Ok(_) => reference_name(reference),
                Err(reason) => reference_label(reference, reason),
            };
        }
        if schema.is_null() {
            return String::new();
        }
        if let Some(allowed) = schema.as_bool() {
            return if allowed { "any" } else { "never" }.to_owned();
        }
        let kind = text(&schema["type"]);
        let format = clipped(text(&schema["format"]), 60);
        if depth >= MAX_SCHEMA_DEPTH {
            return if kind.is_empty() {
                "…".to_owned()
            } else {
                clipped(kind, 60)
            };
        }

        let mut lineage = ancestors.to_vec();
        lineage.push(schema);
        if kind == "array" || schema["items"].is_object() {
            let element = self.shape(&schema["items"], depth + 1, &lineage);
            return format!("{}[]", if element.is_empty() { "any" } else { &element });
        }
        if let Some(properties) = schema["properties"].as_object() {
            let fields = preview(
                properties.iter().map(|(name, property)| {
                    let required =
                        items(&schema["required"]).any(|value| value.as_str() == Some(name));
                    field(name, required, &self.shape(property, depth + 1, &lineage))
                }),
                MAX_SCHEMA_FIELDS,
            );
            return format!("{{{}}}", fields.join(", "));
        }
        if schema["additionalProperties"].is_object() {
            let val = self.shape(&schema["additionalProperties"], depth + 1, &lineage);
            return format!("map<string, {}>", if val.is_empty() { "any" } else { &val });
        }
        for (keyword, separator) in [("allOf", " & "), ("oneOf", " | "), ("anyOf", " | ")] {
            let alternatives = preview(
                items(&schema[keyword]).map(|schema| self.shape(schema, depth + 1, &lineage)),
                MAX_SCHEMA_FIELDS,
            );
            if !alternatives.is_empty() {
                return alternatives.join(separator);
            }
        }

        let types = strings(&schema["type"]).join(" | ");
        let kind = if !kind.is_empty() {
            clipped(kind, 60)
        } else if !types.is_empty() {
            types
        } else {
            "any".to_owned()
        };
        let values = preview(items(&schema["enum"]).map(literal), MAX_SCHEMA_FIELDS);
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
            constraints.push(format!("default: {}", literal(default)));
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
    item: &'a Value,
    detail: &'a Value,
}

struct Projection<'a> {
    writer: &'a mut BoundedWriter,
    markdown: bool,
}

impl Projection<'_> {
    fn line(&mut self, line: &str) {
        self.writer.push_complete_line(line);
    }

    fn cell(&mut self, cell: &str, limit: usize) -> String {
        if self.markdown {
            self.writer.escape_md_cell(cell, limit)
        } else {
            self.writer.escape_text_cell(cell, limit)
        }
    }

    fn heading(&mut self, level: usize, title: &str) {
        let title = self.cell(title, 512);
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

fn entries(value: &Value) -> impl Iterator<Item = (&str, &Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), value))
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn clipped(value: &str, characters: usize) -> String {
    if let Some((end, _)) = value.char_indices().nth(characters) {
        format!("{}…", &value[..end])
    } else {
        value.to_owned()
    }
}

fn preview(values: impl Iterator<Item = String>, limit: usize) -> Vec<String> {
    let mut values = values.take(limit + 1).collect::<Vec<_>>();
    if values.len() > limit {
        values[limit] = "…".to_owned();
    }
    values
}

fn strings(value: &Value) -> Vec<String> {
    preview(
        items(value)
            .filter_map(Value::as_str)
            .map(|value| clipped(value, 100)),
        8,
    )
}

fn literal(value: &Value) -> String {
    match value {
        Value::String(value) => clipped(value, 64),
        Value::Array(_) => "[…]".to_owned(),
        Value::Object(_) => "{…}".to_owned(),
        _ => value.to_string(),
    }
}

fn media_types(root: &Value, operation: &Value, field: &str) -> String {
    strings(operation.get(field).unwrap_or(&root[field])).join(", ")
}

fn required(required: bool) -> &'static str {
    if required {
        "yes"
    } else {
        "no"
    }
}

fn field(name: &str, required: bool, shape: &str) -> String {
    let marker = if required { '*' } else { '?' };
    format!("{}{marker}: {shape}", clipped(name, 80))
}

fn resolve_json_pointer<'a>(mut current: &'a Value, pointer: &str) -> Option<&'a Value> {
    for raw_segment in pointer.strip_prefix('/')?.split('/') {
        let decoded = urlencoding::decode(raw_segment).ok()?;
        let token = decoded.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&token)?,
            Value::Array(arr) => arr.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn reference_name(reference: &str) -> String {
    let name = reference.rsplit('/').next().unwrap_or(reference);
    let decoded = urlencoding::decode(name).unwrap_or_else(|_| name.into());
    clipped(&decoded.replace("~1", "/").replace("~0", "~"), 100)
}

fn reference_label(reference: &str, reason: &str) -> String {
    format!("{} ({reason})", reference_name(reference))
}

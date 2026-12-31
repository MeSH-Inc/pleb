//! Markdown option reference generated from the clap definition and the argument schemas.
//!
//! Each row joins a `Cli::command()` argument to the schema property of the field that
//! declares it, so flag spellings, parameter names, types, bounds, defaults and
//! descriptions all come from that one declaration.

use clap::{ArgAction, CommandFactory};
use schemars::JsonSchema;
use serde_json::{Map, Value};

use crate::arguments::extract::ExtractArguments;
use crate::arguments::fetch::FetchArguments;
use crate::arguments::search::SearchArguments;
use crate::arguments::traversal::{CrawlArguments, MapArguments};
use crate::arguments::{catalog_input_schema, HTTP_URL_PATTERN};
use crate::cli::{
    Cli, ExtractCommandLine, FetchCommandLine, GlobalArguments, NetworkArguments,
    SearchCommandLine, StorageStateArguments,
};
use crate::mcp::{
    CrawlToolArguments, ExtractToolArguments, FetchToolArguments, MapToolArguments,
    SearchToolArguments,
};
use crate::surface::SHA256_PATTERN;

/// A generated reference table, placed between `<!-- pleb:reference <name> -->` markers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceTable {
    Fetch,
    Extract,
    Search,
    Crawl,
    Map,
    /// Transport flags of the commands that build a network runtime.
    Network,
    /// Flags every subcommand accepts.
    Global,
}

impl ReferenceTable {
    pub const ALL: [Self; 7] = [
        Self::Fetch,
        Self::Extract,
        Self::Search,
        Self::Crawl,
        Self::Map,
        Self::Network,
        Self::Global,
    ];

    /// Marker name of the table, which is also the subcommand name of an operation table.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Extract => "extract",
            Self::Search => "search",
            Self::Crawl => "crawl",
            Self::Map => "map",
            Self::Network => "network",
            Self::Global => "global",
        }
    }
}

/// Renders `table` as a Markdown table ending in a newline.
pub fn reference_table(table: ReferenceTable) -> String {
    let history = catalog_input_schema::<crate::cli::HistoryCommandLine>();
    match table {
        ReferenceTable::Fetch => operation_table::<FetchArguments, FetchToolArguments>(
            table,
            &[catalog_input_schema::<FetchCommandLine>(), history],
        ),
        ReferenceTable::Extract => operation_table::<ExtractArguments, ExtractToolArguments>(
            table,
            &[catalog_input_schema::<ExtractCommandLine>()],
        ),
        ReferenceTable::Search => operation_table::<SearchArguments, SearchToolArguments>(
            table,
            &[catalog_input_schema::<SearchCommandLine>(), history],
        ),
        ReferenceTable::Crawl => operation_table::<CrawlArguments, CrawlToolArguments>(
            table,
            &[catalog_input_schema::<StorageStateArguments>(), history],
        ),
        ReferenceTable::Map => operation_table::<MapArguments, MapToolArguments>(table, &[history]),
        ReferenceTable::Network => {
            flag_table::<NetworkArguments>(&network_command().get_arguments().collect::<Vec<_>>())
        }
        ReferenceTable::Global => flag_table::<GlobalArguments>(
            &Cli::command()
                .get_arguments()
                .filter(|argument| argument.is_global_set())
                .collect::<Vec<_>>(),
        ),
    }
}

fn network_command() -> clap::Command {
    <NetworkArguments as clap::Args>::augment_args(clap::Command::new("network"))
}

struct Row {
    command_line: String,
    parameter: String,
    schema: Value,
    default: String,
}

/// Table of operation `table`: rows for the shared argument composite `Shared`, the
/// command-line-only groups `command_line`, and the MCP-only parameters of `Tool`.
fn operation_table<Shared: JsonSchema, Tool: JsonSchema>(
    table: ReferenceTable,
    command_line: &[Value],
) -> String {
    let command = Cli::command();
    let subcommand = command
        .find_subcommand(table.name())
        .unwrap_or_else(|| panic!("pleb declares no {} subcommand", table.name()));
    let network = network_command();
    let shared = properties(&catalog_input_schema::<Shared>());
    let tool = properties(&catalog_input_schema::<Tool>());

    let mut positional = Vec::new();
    let mut flags = Vec::new();
    for argument in subcommand.get_arguments() {
        let id = argument.get_id().as_str();
        if argument.is_hide_set() || network.get_arguments().any(|other| other.get_id() == id) {
            continue;
        }
        let (parameter, schema) = if shared.contains_key(id) {
            (format!("`{id}`"), tool[id].clone())
        } else {
            let schema = command_line
                .iter()
                .find_map(|group| properties(group).get(id).cloned())
                .unwrap_or_else(|| panic!("pleb {} argument '{id}' has no schema", table.name()));
            ("—".to_owned(), schema)
        };
        let row = Row {
            command_line: flag_spelling(argument),
            parameter,
            schema,
            default: command_line_default(argument),
        };
        if argument.is_positional() {
            positional.push(row);
        } else {
            flags.push(row);
        }
    }
    for name in shared.keys() {
        assert!(
            subcommand
                .get_arguments()
                .any(|argument| argument.get_id() == name.as_str()),
            "pleb {} declares no flag for '{name}'",
            table.name()
        );
    }
    let parameters_only = tool
        .iter()
        .filter(|(name, _)| !shared.contains_key(*name))
        .map(|(name, schema)| Row {
            command_line: "—".to_owned(),
            parameter: format!("`{name}`"),
            default: schema_default(schema),
            schema: schema.clone(),
        });
    let rows: Vec<Row> = positional
        .into_iter()
        .chain(parameters_only)
        .chain(flags)
        .collect();

    let mut text = String::from(
        "| CLI flag | MCP parameter | Type | Default | Description |\n\
         | :--- | :--- | :--- | :--- | :--- |\n",
    );
    for row in rows {
        text.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            row.command_line,
            row.parameter,
            value_type(&row.schema),
            row.default,
            description(&row.schema),
        ));
    }
    text
}

/// Table of command-line flags declared by group `Group`, with their environment variables.
fn flag_table<Group: JsonSchema>(arguments: &[&clap::Arg]) -> String {
    let schemas = properties(&catalog_input_schema::<Group>());
    let mut text = String::from(
        "| Flag | Environment variable | Type | Default | Description |\n\
         | :--- | :--- | :--- | :--- | :--- |\n",
    );
    for argument in arguments {
        let id = argument.get_id().as_str();
        let schema = schemas
            .get(id)
            .unwrap_or_else(|| panic!("flag '{id}' has no schema"));
        let environment = argument.get_env().map_or_else(
            || "—".to_owned(),
            |name| format!("`{}`", name.to_string_lossy()),
        );
        text.push_str(&format!(
            "| {} | {environment} | {} | {} | {} |\n",
            flag_spelling(argument),
            value_type(schema),
            command_line_default(argument),
            description(schema),
        ));
    }
    text
}

fn properties(schema: &Value) -> Map<String, Value> {
    schema["properties"]
        .as_object()
        .cloned()
        .expect("argument schema declares properties")
}

/// `` `-n`, `--limit` `` for a flag, or `` `<URL>` `` for a positional argument.
fn flag_spelling(argument: &clap::Arg) -> String {
    if argument.is_positional() {
        let name = argument
            .get_value_names()
            .and_then(|names| names.first())
            .map_or_else(
                || argument.get_id().as_str().to_ascii_uppercase(),
                ToString::to_string,
            );
        let repeated = if matches!(argument.get_action(), ArgAction::Append) {
            "..."
        } else {
            ""
        };
        return format!("`<{name}>{repeated}`");
    }
    let long = argument
        .get_long()
        .map(|long| format!("`--{long}`"))
        .expect("every flag has a long spelling");
    match argument.get_short() {
        Some(short) => format!("`-{short}`, {long}"),
        None => long,
    }
}

fn command_line_default(argument: &clap::Arg) -> String {
    let values: Vec<String> = argument
        .get_default_values()
        .iter()
        .map(|value| format!("`{}`", value.to_string_lossy()))
        .collect();
    if values.is_empty() {
        "—".to_owned()
    } else {
        values.join(", ")
    }
}

fn schema_default(schema: &Value) -> String {
    match schema.get("default") {
        None | Some(Value::Null | Value::Bool(false)) => "—".to_owned(),
        Some(Value::Array(items)) if items.is_empty() => "—".to_owned(),
        Some(Value::String(text)) => format!("`{text}`"),
        Some(other) => format!("`{other}`"),
    }
}

/// The values of an enum schema, whether spelled as `enum` or as a `oneOf` of constants.
fn enum_values(schema: &Value) -> Option<Vec<String>> {
    let members: Vec<&Value> = match (schema.get("enum"), schema.get("oneOf")) {
        (Some(Value::Array(members)), _) => members.iter().collect(),
        (None, Some(Value::Array(variants))) => variants
            .iter()
            .map(|variant| variant.get("const"))
            .collect::<Option<_>>()?,
        _ => return None,
    };
    Some(
        members
            .into_iter()
            .filter_map(Value::as_str)
            .map(|member| format!("`{member}`"))
            .collect(),
    )
}

/// The JSON type of `schema` other than `null`.
fn schema_kind(schema: &Value) -> Option<&str> {
    match schema.get("type")? {
        Value::String(kind) => Some(kind),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .find(|kind| *kind != "null"),
        _ => None,
    }
}

fn value_type(schema: &Value) -> String {
    if let Some(values) = enum_values(schema) {
        return values.join(", ");
    }
    let bound = |name: &str| schema.get(name).and_then(Value::as_u64);
    match schema_kind(schema) {
        Some("integer") => match (bound("minimum"), bound("maximum")) {
            (Some(minimum), Some(maximum)) => format!("integer `{minimum}..={maximum}`"),
            (Some(minimum), None) if minimum > 0 => format!("integer `>= {minimum}`"),
            _ => "integer".to_owned(),
        },
        Some("string") => match schema.get("pattern").and_then(Value::as_str) {
            Some(HTTP_URL_PATTERN) => "HTTP(S) URL".to_owned(),
            Some(SHA256_PATTERN) => "64 hex digits".to_owned(),
            _ => "string".to_owned(),
        },
        Some("array") => {
            let item = match schema.get("items") {
                Some(item) if schema_kind(item) == Some("object") => "objects".to_owned(),
                Some(item) => value_type(item),
                None => "values".to_owned(),
            };
            let count = match (bound("minItems"), bound("maxItems")) {
                (Some(minimum), Some(maximum)) => format!(", `{minimum}..={maximum}` items"),
                (None, Some(maximum)) => format!(", at most `{maximum}`"),
                _ => String::new(),
            };
            format!("list of {item}{count}")
        }
        Some(kind) => kind.to_owned(),
        None => panic!("schema without a type: {schema}"),
    }
}

/// The field's whole doc comment, followed by the doc comments of documented enum
/// variants, on one line that is safe inside a table cell.
fn description(schema: &Value) -> String {
    let mut text = schema
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("argument without a doc comment: {schema}"))
        .to_owned();
    let variants = schema
        .get("oneOf")
        .or_else(|| schema.get("items").and_then(|items| items.get("oneOf")));
    for variant in variants.and_then(Value::as_array).into_iter().flatten() {
        if let (Some(name), Some(meaning)) = (
            variant.get("const").and_then(Value::as_str),
            variant.get("description").and_then(Value::as_str),
        ) {
            text.push_str(&format!(" `{name}`: {meaning}"));
        }
    }
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

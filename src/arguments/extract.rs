//! Arguments of CLI `pleb extract` and MCP `pleb_extract`, and their offline validation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::document::{SelectionArguments, TextArguments};
use super::{parse_group, ArgumentError, ByteOffset, HttpUrl, NonblankString, Parameter};
use crate::extract::{ExtractOptions, OutputFormat};
use crate::policy::ResourceListing;

/// What offline extraction delivers and how it reads the input.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ExtractDocumentArguments {
    /// Pin acquired_sha256.
    ///
    /// Verify the complete local input before projecting any part of it.
    #[arg(
        long = "expect-sha256",
        alias = "expected-sha256",
        value_name = "SHA256",
        long_help = "Require this SHA-256 of the local bytes before extraction",
        help = "Pin the input SHA-256"
    )]
    pub expected_sha256: Option<super::Sha256Digest>,
    /// tables then TABLE:ROW (1-based).
    #[arg(long, value_name = "tables|TABLE:ROW")]
    pub structure: Option<crate::extract::structure_view::StructureSelection>,
    /// Delivered format.
    #[arg(long, value_enum, default_value_t)]
    pub format: OutputFormat,
    /// Resource listing.
    #[arg(long, value_enum, default_value_t)]
    pub resources: ResourceListing,
    /// Resume at next_offset.
    #[arg(long, default_value_t)]
    pub offset: ByteOffset,
    /// Base URL; never fetched.
    ///
    /// Resolves relative links and supplies the base href fallback and metadata; relative
    /// links stay unexpanded without it.
    #[arg(long)]
    pub url: Option<HttpUrl>,
    /// Input MIME type.
    ///
    /// Inferred from the file or URL extension when omitted; defaults to `text/html`.
    #[arg(long)]
    pub content_type: Option<NonblankString>,
}

/// Options shared by CLI `pleb extract` and MCP `pleb_extract`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractArguments {
    #[command(flatten)]
    #[schemars(flatten)]
    pub document: ExtractDocumentArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub text: TextArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub selection: SelectionArguments,
}

/// Validated offline extraction request.
#[derive(Clone, Debug)]
pub struct ExtractPlan {
    pub expected_sha256: Option<super::Sha256Digest>,
    pub options: ExtractOptions,
    /// Origin URL given for link resolution.
    pub url: Option<url::Url>,
    /// MIME type given for the input.
    pub content_type: Option<String>,
    /// Append the resource descriptor manifest.
    pub resource_manifest: bool,
    /// Deliver metadata without the body.
    pub metadata_only: bool,
}

impl ExtractPlan {
    /// Base URL of extraction: the given origin, or the sentinel that leaves relative links
    /// unexpanded.
    pub fn base_url(&self) -> url::Url {
        self.url.clone().unwrap_or_else(|| {
            url::Url::parse(crate::extract::url::OFFLINE_NO_BASE_URL)
                .expect("static offline sentinel URL is valid")
        })
    }
}

impl ExtractArguments {
    /// Parses each leaf group from an MCP argument object.
    pub fn from_map(arguments: &Map<String, Value>) -> Result<Self, ArgumentError> {
        Ok(Self {
            document: parse_group(arguments)?,
            text: parse_group(arguments)?,
            selection: parse_group(arguments)?,
        })
    }

    /// Applies every rule both surfaces share and builds the domain options.
    pub fn validate(self) -> Result<ExtractPlan, ArgumentError> {
        let Self {
            document,
            text,
            selection,
        } = self;
        let format = document.format;
        selection.validate(format, document.offset.get(), document.structure.is_some())?;
        let url = document.url.map(|url| url.as_url().clone());
        if url
            .as_ref()
            .is_some_and(|url| !url.username().is_empty() || url.password().is_some())
        {
            return Err(ArgumentError::rule(
                "{0} must not contain userinfo credentials",
                [Parameter::named("url")],
            ));
        }
        let metadata_only = selection.metadata_only;
        Ok(ExtractPlan {
            expected_sha256: document.expected_sha256,
            options: selection.into_extract_options(
                format,
                text,
                document.offset.get(),
                document.structure,
            ),
            url,
            content_type: document.content_type.map(NonblankString::into_string),
            resource_manifest: document.resources == ResourceListing::Manifest,
            metadata_only,
        })
    }
}

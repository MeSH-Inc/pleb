# Structured reads and captured relationships

A table reader must distinguish an explicit empty cell, an inherited cell and a missing coordinate even when they produce identical Markdown. The user chose internal structure with on-demand access and capture-time preservation. This document specifies the W7 boundary of [the pre-GA program](73-architecture-and-qualification.md).

## Coordinates and limits

Each source cell has one zero-based origin, a nonempty rectangular span, a role, explicit header references where present and one half-open UTF-8 byte range in the complete projected Markdown. An explicit blank has a zero-length range. Refer to the original cell for every coordinate in its rectangle. A coordinate outside all recorded rectangles has no known value. A section, excerpt, or client response never changes these offsets. Bound tables, cells, slots, references and serialized size before amplification. Check ranges and nonoverlap on construction and when opening an archive. The only permitted inference from PDF geometry is labeled inferred layout. A native header carries its original role independently of any header association inferred from position.

## Header assignments

Resolve relationships while the original parsed document is available. For the supported dense HTML subset, follow the [WHATWG header assignment algorithm](https://html.spec.whatwg.org/multipage/tables.html#algorithm-for-assigning-header-cells). An explicit list of same-table header IDs takes precedence, including an empty list. With no list, use the direction of scoped headers, the presence of data in each band of an automatic header, and any intervening blocks of headers separated by data. Exclude empty headers. Native row and column group scopes use the parsed row sections and column declarations. Reject an unknown or crossing group instead of guessing. Store the resulting data-cell links in source order. ARIA contributes explicit row and column roles in supported rectangular layouts. Only declared links supply parents for header cells.

The public row uses one-based cell indices. `declared_headers` distinguishes an explicit list from computed associations. `headers` contains the direct links. Each source cell appears once across row and context, with its original role, span and byte range. A row in another group may therefore have identical Markdown but a different relationship digest. A cycle, missing target, exhausted reference budget, incomplete grid or unusable projection cannot yield a complete row. Resolve at most 8,192 references and visit at most 1,048,576 candidate headers per document table pass.

## Public reads

- Pass `--structure tables` for a compact inventory or `--structure 1:3` for the third logical row of the first table. Fetch, extract and evidence read support the same selector in CLI and full-profile MCP (`structure`). The compact profile advertises only supported inputs. Table and row selectors start at one. Quote byte offsets start at zero.
- The JSON `structure` result identifies the source digest, projection digest, extractor, scope, origin and completeness. A row includes original cell coordinates and ranges, declared or inferred header context, and any inherited values needed to interpret it. Evidence supplies same-snapshot citations. Keep Markdown as the default output. Plain text should be understandable on its own.
- A bounded result either supplies a complete supported relationship or says what prevented delivery. Withhold ambiguous coordinates, unavailable historical structure, or a row that does not fit. Never split a relationship or synthesize a missing fact. Carry the original digest or citation into an actionable follow-up. An unavailable row is never a literal absence certificate.
- The archived relationship index belongs to its immutable source and original projection. Store a versioned, independently hashed envelope binding that index to the snapshot, acquisition, projection, recipe, scope and extractor. Preserve historical records byte for byte. Later extraction is a separate interpretation.
- Use unambiguous grouped context to select rows for focus and evidence search. Preserve source whitespace and exact quotes. Keep literal absence scoped to complete literal searches. Retrieval variants such as PDF dehyphenation do not change source bytes.

## Verification

Test paired controls for blank versus inherited cells, row and column spans, explicit headers, identical text in swapped columns, sparse incomplete tables, embedded multibyte characters, repeated values, tiny budgets, digest changes, capture, offline reopen and injected archive mismatch. Check real serialized CLI and MCP replies. Test PDF row binding separately from declared HTML semantics. Log controlled comparisons and unknowns independently of contract gates.


# Milestone 13 — OpenAPI Operation Reader

## 1. Purpose and Scope

OpenAPI 3.x and Swagger 2.0 JSON documents use the structured-data reader in `clean` and `article` modes. Markdown and text output expose operation signatures, parameters, request bodies, responses, and schema references. The API title comes from `info.title` when it is present and nonempty.

A matching specification version and an object-valued `paths` field select the operation reader. Other JSON uses the generic projection. Full extraction and HTML output use the existing JSON rendering paths.

## 2. Projection Contract

- The document opens with version, server or base URL, and authentication metadata. A bounded index lists operations by sorted path and canonical HTTP method order.
- Each operation has its own level-two heading. Path parameters carry forward into the operation, and operation parameters replace path parameters with the same name and location. Request and response media types stay associated with their schemas.
- Local JSON Pointer references resolve within the document, with a four-hop limit and cycle detection. The schema index marks required fields with `*` and presents reference names alongside compact type summaries.
- The reader applies the structured-data input limit of 4 MiB and caps its projection at 128 KiB. It reports output omissions through the existing structured-data warning.

## 3. Verification

- The OpenAPI corpus fixture exercises the operation projection and exact Full text rendering of canonical pretty JSON.
- Offline extraction tests cover focus, exact section selection, Swagger 2.0 body and form parameters, cyclic references, and the generic JSON fallback.
- The original corpus cohort retains its signal-density floor of `0.522` and the ratchet remains at `1.000`.

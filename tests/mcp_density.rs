//! Test-only transport for bench/task_eval/mcp_density.py. Loopback batch
//! and crawl fixtures cannot be served through the public MCP executable.
mod common;

#[tokio::test]
#[ignore = "driven by bench/task_eval/mcp_density.py on loopback"]
async fn replay() {
    use std::io::Write;
    for line in std::io::stdin().lines() {
        let call: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let reading = call["params"]["name"] == "pleb_search"
            && call["params"]["arguments"].get("read_bytes").is_some();
        let reply = common::mcp_fixture_call(call, true).await;
        if reading && reply["result"]["isError"] == false {
            let catalog = contract_catalog(SchemaOperation::Search);
            let schema = &catalog["outputs"]["mcp_structured"];
            assert!(
                schema_accepts_strict(schema, schema, &reply["result"]["structuredContent"]),
                "{reply}"
            );
        }
        println!("MCP_REPLY {reply}");
        std::io::stdout().flush().unwrap();
    }
}

use common::{mcp_fixture_call, mcp_fixture_protocol, schema_accepts_strict};
use pleb::schema::{contract_catalog, SchemaOperation};
use serde_json::{json, Value};

fn extract(args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":"測試 \" \\ 🧭","method":"tools/call",
        "params":{"name":"pleb_extract","arguments":args}})
}

#[tokio::test]
async fn structured_extract_preserves_body_and_satisfies_strict_schema() {
    let input = "Crème 東京 👋 <|endoftext|> \"quoted\" \\ data.\n".repeat(24);
    let request = extract(json!({"content":input,"content_type":"text/plain"}));
    let full = mcp_fixture_call(request, false).await;
    let result = &full["result"];
    assert_eq!(result["isError"], false, "{full}");
    assert_eq!(result["content"][0]["text"].as_str().unwrap(), input);
    let catalog = contract_catalog(SchemaOperation::Extract);
    let schema = &catalog["outputs"]["mcp_structured"];
    assert!(
        schema_accepts_strict(schema, schema, &result["structuredContent"]),
        "{full}"
    );
}

#[tokio::test]
async fn legacy_protocol_keeps_prose_and_removed_compact_flag_is_rejected() {
    let old = mcp_fixture_protocol(extract(json!({"content":"hello"})), false, "2024-11-05").await;
    assert_eq!(old["result"]["isError"], false);
    assert!(old["result"].get("structuredContent").is_none());
    assert!(old["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Content-Type:"));
    for mut args in [
        json!({"compact":true}),
        json!({"compact":false}),
        json!({"compact":1}),
        json!({"max_tokens":256}),
        json!({"reserve_tokens":64}),
    ] {
        args["content"] = json!("hello");
        let reply = mcp_fixture_call(extract(args), false).await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
}

#[tokio::test]
async fn structured_extract_preserves_find_absence_and_valid_continuations() {
    for options in [
        json!({"find":"unmentioned"}),
        json!({"find":"return"}),
        json!({"max_bytes":100}),
        json!({"metadata_only":true}),
    ] {
        let mut args = options;
        args["content"] = json!("The return window is fourteen days. ".repeat(24));
        args["content_type"] = json!("text/plain");
        let reply = mcp_fixture_call(extract(args.clone()), false).await;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let meta = &reply["result"]["structuredContent"];
        let catalog = contract_catalog(SchemaOperation::Extract);
        let schema = &catalog["outputs"]["mcp_structured"];
        assert!(schema_accepts_strict(schema, schema, meta), "{reply}");
        assert_eq!(meta["acquired_sha256"].as_str().map(str::len), Some(64));
        assert!(meta.get("timing_ms").is_none());
        assert!(meta.get("content_bytes").is_none());
        if args["find"] == "unmentioned" {
            assert_eq!(meta["find_result"]["certified_absent"], true, "{meta}");
        } else if args.get("max_bytes").is_some() {
            assert!(meta["next_offset"].as_u64().unwrap() > 0);
        } else if args["metadata_only"] == true {
            assert_eq!(reply["result"]["content"][0]["text"], "");
        }
    }
}

#[tokio::test]
async fn structured_extract_bounds_single_doc_and_emits_one_line_tool_errors() {
    let large = extract(
        json!({"content":"word ".repeat(58000),"content_type":"text/plain","max_bytes":262144}),
    );
    let reply = mcp_fixture_call(large, false).await;
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    assert!(result["content"][0]["text"].as_str().unwrap().len() <= 262_144);
    assert_eq!(result["structuredContent"]["truncated"], true);
    assert!(result["structuredContent"]["next_offset"].as_u64().unwrap() > 0);

    let unsupported = extract(json!({"content":"some input","content_type":"image/png"}));
    let reply = mcp_fixture_call(unsupported, false).await;
    let result = &reply["result"];
    assert_eq!(result["isError"], true, "{reply}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(text.lines().count(), 1, "{reply}");
    for key in ["kind", "error", "hint"] {
        let value = result["structuredContent"][key].as_str().unwrap();
        assert!(!value.is_empty() && text.contains(value), "{key}: {reply}");
    }
}

#[tokio::test]
async fn search_read_rejects_invalid_budgets_and_conflicting_options_before_search() {
    let request = |mut args: Value| {
        args["query"] = json!("Report policy");
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
               "params":{"name":"pleb_search","arguments":args}})
    };
    for args in [
        json!({"read_bytes":0}),
        json!({"read_bytes":12001}),
        json!({"read_bytes":1000,"limit":11}),
        json!({"outline":true,"limit":11}),
        json!({"outline":true,"urls_only":true}),
        json!({"outline":true,"focus":"topic"}),
        json!({"focus":"topic"}),
        json!({"no_links":true}),
        json!({"read_bytes":1000,"compact":false}),
        json!({"read_bytes":1000,"urls_only":true}),
    ] {
        let reply = mcp_fixture_call(request(args), false).await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    let old = mcp_fixture_protocol(request(json!({"read_bytes":1000})), false, "2024-11-05").await;
    assert_eq!(old["error"]["code"], -32602, "{old}");
    let old_outline =
        mcp_fixture_protocol(request(json!({"outline":true})), false, "2024-11-05").await;
    assert_eq!(old_outline["error"]["code"], -32602, "{old_outline}");
}

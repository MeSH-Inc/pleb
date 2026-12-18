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

fn tokens(line: &Value) -> usize {
    tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&format!("{line}\n"))
        .len()
}

#[tokio::test]
async fn exact_budget_includes_id_escaping_metadata_and_follow_up() {
    let input = "Crème 東京 👋 <|endoftext|> \"quoted\" \\ data.\n".repeat(24);
    let mut request = extract(json!({"content":input,"content_type":"text/plain","compact":true}));
    let full = mcp_fixture_call(request.clone(), false).await;
    let result = &full["result"];
    assert_eq!(result["isError"], false, "{full}");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("<|endoftext|>"));
    let catalog = contract_catalog(SchemaOperation::Extract);
    let schema = &catalog["outputs"]["mcp_structured"];
    assert!(
        schema_accepts_strict(schema, schema, &result["structuredContent"]),
        "{full}"
    );
    let n = tokens(&full);
    assert!(n > 128);
    let args = &mut request["params"]["arguments"];
    args.as_object_mut().unwrap().remove("compact");
    args["max_tokens"] = json!(n + 75);
    args["reserve_tokens"] = json!(75);
    let exact = mcp_fixture_call(request.clone(), false).await;
    assert_eq!(exact, full);
    request["params"]["arguments"]["reserve_tokens"] = json!(76);
    let short = mcp_fixture_call(request, false).await;
    assert!(tokens(&short) < n);
    let failure = &short["result"]["structuredContent"];
    assert_eq!(short["result"]["isError"], true);
    assert_eq!(failure["kind"], "token_budget");
    assert_eq!(failure["required_tokens"], n);
    assert_eq!(short["result"]["content"], json!([]));
    let schema = &catalog["errors"]["mcp_tool_error"];
    assert!(schema_accepts_strict(schema, schema, failure), "{failure}");
}

#[tokio::test]
async fn compact_requires_structured_negotiation_and_valid_reservation() {
    let call = extract(json!({"content":"hello","compact":true}));
    let old = mcp_fixture_protocol(call, false, "2024-11-05").await;
    assert_eq!(old["error"]["code"], -32602, "{old}");
    let old = mcp_fixture_protocol(extract(json!({"content":"hello"})), false, "2024-11-05").await;
    assert_eq!(old["result"]["isError"], false);
    assert!(old["result"].get("structuredContent").is_none());
    for mut args in [
        json!({"max_tokens":127}),
        json!({"max_tokens":128,"reserve_tokens":1}),
        json!({"max_tokens":128,"reserve_tokens":1000}),
        json!({"reserve_tokens":0}),
        json!({"compact":false,"max_tokens":250}),
        json!({"max_tokens":130.5}),
        json!({"max_tokens":256,"reserve_tokens":-1}),
        json!({"compact":1}),
    ] {
        args["content"] = json!("hello");
        let reply = mcp_fixture_call(extract(args), false).await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    let mut large_id = extract(json!({"content":"hello","max_tokens":128}));
    large_id["id"] = json!("0123456789".repeat(80));
    let reply = mcp_fixture_call(large_id, false).await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
}

#[tokio::test]
async fn compact_preserves_find_absence_and_valid_continuations() {
    for options in [
        json!({"find":"unmentioned"}),
        json!({"find":"return"}),
        json!({"max_bytes":100}),
        json!({"metadata_only":true}),
    ] {
        let mut args = options;
        args["content"] = json!("The return window is fourteen days. ".repeat(24));
        args["content_type"] = json!("text/plain");
        let normal = mcp_fixture_call(extract(args.clone()), false).await;
        args["compact"] = json!(true);
        let small = mcp_fixture_call(extract(args.clone()), false).await;
        assert_eq!(small["result"]["isError"], false, "{small}");
        let meta = &small["result"]["structuredContent"];
        for key in [
            "acquired_sha256",
            "find_result",
            "truncated",
            "next_offset",
            "warning",
            "content_outcome",
        ] {
            assert_eq!(
                meta[key], normal["result"]["structuredContent"][key],
                "{key}"
            );
        }
        if args["find"] == "unmentioned" {
            assert_eq!(meta["find_result"]["certified_absent"], true, "{meta}");
        } else if args.get("max_bytes").is_some() {
            assert!(meta["next_offset"].as_u64().unwrap() > 0);
        } else if args["metadata_only"] == true {
            assert_eq!(small["result"]["content"][0]["text"], "");
        }
    }
}

#[tokio::test]
async fn compact_reports_wire_overflow_and_short_tool_errors() {
    let large = extract(
        json!({"content":"word ".repeat(58000),"content_type":"text/plain","max_tokens":128,"max_bytes":262144}),
    );
    let reply = mcp_fixture_call(large, false).await;
    assert_eq!(
        reply["result"]["structuredContent"]["kind"],
        "wire_limit",
        "{}",
        reply.to_string().chars().take(300).collect::<String>()
    );
    assert!(tokens(&reply) <= 128);
    let unsupported =
        extract(json!({"content":"some input","content_type":"image/png","compact":true}));
    let reply = mcp_fixture_call(unsupported, false).await;
    let result = &reply["result"];
    assert_eq!(result["isError"], true, "{reply}");
    assert_eq!(result["content"], json!([]));
    for key in ["kind", "error", "hint"] {
        assert!(result["structuredContent"][key].is_string(), "{reply}");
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
        json!({"read_bytes":1000,"compact":false}),
        json!({"read_bytes":1000,"urls_only":true}),
    ] {
        let reply = mcp_fixture_call(request(args), false).await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    let old = mcp_fixture_protocol(request(json!({"read_bytes":1000})), false, "2024-11-05").await;
    assert_eq!(old["error"]["code"], -32602, "{old}");
}

#[path = "../common/mod.rs"]
mod common;

mod cli;
mod documentation;
mod extract_cli;
mod mcp_and_setup;
mod piped_output;
mod schema;
mod stats;

/// `pleb` with state under `home`, no home CEF or keychain, and no CDP or proxy from the environment.
fn pleb(home: impl AsRef<std::path::Path>) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"));
    command
        .env("PLEB_HOME", home.as_ref())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_MCP_PROFILE")
        .env_remove("PLEB_CDP_URL");
    common::scrub_proxy_env(&mut command);
    command
}

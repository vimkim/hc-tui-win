#![cfg(windows)]

//! Opt-in read-only smoke test against a running local Windows `hc.exe`.
//! Run with:
//!   cargo +stable test -p hc-proto --test windows_live_smoke -- --ignored --nocapture

use hc_proto::client::Client;
use hc_proto::endpoint::{self, Sys};

#[tokio::test]
#[ignore = "connects read-only to a live local Windows hc.exe session"]
async fn local_hc_connect_reads_hello_and_terminal_list() {
    let env = endpoint::env_snapshot();
    let ep = endpoint::resolve(&env, None, None, &Sys).expect("resolve local endpoint");
    assert!(!ep.is_remote());

    let client = Client::connect(&ep, None)
        .await
        .expect("connect to local hc.exe via hc connect");
    let hello = client.hello();
    println!(
        "connected: core={} version={} features={:?}",
        hello.core.name, hello.version, hello.features
    );

    let result = client
        .call("terminal.list", None)
        .await
        .expect("terminal.list");
    let terminals = result["terminals"]
        .as_array()
        .expect("terminals array in terminal.list response");
    let machines = result["machines"].as_array().map_or(0, std::vec::Vec::len);
    println!(
        "live snapshot: {} terminal(s), {} machine(s)",
        terminals.len(),
        machines
    );
    assert!(!terminals.is_empty(), "expected at least one live terminal");
    client.close().await.expect("clean close");
}

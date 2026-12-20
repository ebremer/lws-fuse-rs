//! Runs the mock server by hand: `cargo run -p lws-mock [-- port] [flat] [paged] [move] [put] [links] [exposed]`.
//!
//! - `flat`: URIs that don't mirror the hierarchy, for a folder added and for what is created
//! - `paged`: lists two members to a page
//! - `move`: clients may move files and folders, which keep their URIs
//! - `put`: what a `PUT` does not find is created, with the name it asks for
//! - `links`, `exposed`: user-defined links, and metadata exposed in listings

use lws_mock::{MockServer, PutCreates, ROOT};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut port = 8765;
    let mut flags = Vec::new();
    for argument in std::env::args().skip(1) {
        match argument.parse() {
            Ok(number) => port = number,
            Err(_) => flags.push(argument),
        }
    }
    let has = |flag: &str| flags.iter().any(|f| f == flag);

    let server = MockServer::start_on(port).await?;
    server.set(|s| {
        s.verbose = true;
        s.page_size = if has("paged") { 2 } else { 0 };
        s.flat_ids = has("flat");
        if has("move") {
            s.movable = vec!["DataResource", "Container"];
        }
        if has("put") {
            s.put_creates = PutCreates::WhatIsAskedFor;
        }
        s.user_defined_links = has("links");
        s.exposed_metadata = has("exposed");
    });
    server.put_file("/alice/hello.txt", "Hello from the mock LWS server\n");
    server.put_file("/alice/docs/readme.md", "# Readme\n");
    server.put_file("/alice/docs/a%3Ab%20%C3%A9.txt", "A name with a colon\n");
    let big: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    server.add_file("/alice/big.bin", ROOT, big, "application/octet-stream");
    if has("flat") {
        server.add("/id/7f3a", Some(ROOT));
        server.add_file(
            "/id/91c2/note.txt",
            "/id/7f3a",
            "Not below it\n",
            "text/plain",
        );
    }
    println!("Storage root:        {}", server.root());
    println!("Storage description: {}", server.description());
    server.run_forever().await;
    Ok(())
}

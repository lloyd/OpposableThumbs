//! Runs `site_scan` on a URL and prints its report:
//! `cargo run -p thumbs-script --example scan -- https://app.example.com/ [script ...]`

use std::sync::Arc;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("a URL to scan");
    let net = Arc::new(thumbs_script::net::RealNet::new().expect("an HTTP client"));
    match thumbs_script::scan::scan(net, &url, args.collect()).await {
        Ok((text, n)) => println!("{text}\n({n} endpoints)"),
        Err(e) => eprintln!("{e}"),
    }
}

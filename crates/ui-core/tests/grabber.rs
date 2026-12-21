//! Site Grabber against a small local site.

use std::net::Ipv4Addr;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use tokio_util::sync::CancellationToken;
use ui_core::grabber::{GrabOptions, crawl};
use ui_core::net::routed::Route;

#[tokio::test(flavor = "multi_thread")]
async fn crawls_depth_filters_and_host() {
    let app = Router::new()
        .route("/", get(|| async { Html(r#"<a href="/docs/">docs</a> <a href="root.zip">z</a> <a href="https://other.example/x.zip">ext</a>"#) }))
        .route("/docs/", get(|| async { Html(r#"<a href="manual.pdf">m</a> <a href="deep/">deeper</a> <a href="skip-me.pdf">s</a> <img src="logo.png">"#) }))
        .route("/docs/deep/", get(|| async { Html(r#"<a href="too-deep.zip">t</a>"#) }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let opts = GrabOptions {
        root: format!("http://{addr}/"),
        max_depth: 1,
        same_host: true,
        exclude: "skip-me".into(),
        extensions: vec!["zip".into(), "pdf".into()],
        ..Default::default()
    };
    let r = crawl(&opts, Route::bind_only("t", Ipv4Addr::LOCALHOST), vec![], |_, _| {}, CancellationToken::new()).await.unwrap();
    let mut names: Vec<_> = r.files.iter().map(|f| f.url.rsplit('/').next().unwrap().to_string()).collect();
    names.sort();
    assert_eq!(names, ["manual.pdf", "root.zip"], "{r:?}");
    assert_eq!(r.pages_crawled, 2);
}

//! Phase 0.5 vertical slice: one URL over every usable adapter, no UI, no DB.
//!
//!   cargo run -p ui-core --release --example vertical_slice -- --list
//!   cargo run -p ui-core --release --example vertical_slice -- --sanity
//!   cargo run -p ui-core --release --example vertical_slice -- <URL> [--out FILE] [--streams N]
//!        [--only IFINDEX,IFINDEX] [--sha256 HEX] [--default-route]
//!
//! `--sanity` asks a public IP echo service over each adapter. Different carriers
//! must report different public IPs; identical IPs mean the weak-host model is
//! routing everything out of one adapter (or both adapters share one upstream).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use tokio_util::sync::CancellationToken;
use ui_core::disk::{Checksum, sha256_file};
use ui_core::net::{self, routed::Route};
use ui_core::scheduler::{self, Lane, Options};
use ui_core::transfer::http::{HttpConn, RequestSpec};

const ECHO_URLS: [&str; 2] = ["https://api.ipify.org", "https://ifconfig.me/ip"];

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn human(b: f64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into())).init();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let only: Option<Vec<u32>> = arg(&args, "--only").map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect());
    let adapters: Vec<_> = net::list_adapters()?
        .into_iter()
        .filter(|a| a.has_gateway && !a.ipv4.is_empty())
        .filter(|a| only.as_ref().is_none_or(|o| o.contains(&a.if_index)))
        .collect();

    println!("Usable adapters (with a default gateway):");
    for a in &adapters {
        println!("  if {:>3}  {:<28} {:?}  {}  {}", a.if_index, a.friendly_name, a.kind, a.ipv4.join(","), a.mac);
    }
    let mut seen: HashMap<String, Vec<&str>> = HashMap::new();
    for a in &adapters {
        for ip in &a.ipv4 {
            let subnet = ip.rsplit_once('.').map(|x| x.0).unwrap_or(ip).to_string();
            seen.entry(subnet).or_default().push(&a.friendly_name);
        }
    }
    for (subnet, names) in seen.iter().filter(|(_, n)| n.len() > 1) {
        println!("  ! {} share subnet {subnet}.x - pinning via IP_UNICAST_IF is required (and tested by --sanity)", names.join(" & "));
    }
    if args.iter().any(|a| a == "--list") {
        return Ok(());
    }
    if adapters.is_empty() {
        anyhow::bail!("no adapter with a gateway found");
    }

    if args.iter().any(|a| a == "--sanity") {
        println!("\nSanity: public egress IP per adapter");
        let mut ips = Vec::new();
        for a in &adapters {
            let route = Route::from_adapter(a);
            let mut got = None;
            for echo in ECHO_URLS {
                let mut conn = HttpConn::new(route.clone());
                let res = conn.get(&RequestSpec::new(echo.parse()?), None).await;
                if let Err(e) = &res {
                    println!("  {:<28} .. {echo}: {e}", a.friendly_name);
                }
                if let Ok(mut r) = res {
                    let mut body = Vec::new();
                    while let Ok(Some(c)) = r.chunk().await {
                        body.extend_from_slice(&c);
                    }
                    got = Some(String::from_utf8_lossy(&body).trim().to_string());
                    break;
                }
            }
            match &got {
                Some(ip) => println!("  {:<28} -> {ip}", a.friendly_name),
                None => println!("  {:<28} -> FAILED (no internet on this adapter?)", a.friendly_name),
            }
            ips.extend(got);
        }
        let mut uniq = ips.clone();
        uniq.sort();
        uniq.dedup();
        println!(
            "\n{} adapters reached the internet, {} distinct public IPs.{}",
            ips.len(),
            uniq.len(),
            if uniq.len() < ips.len() { "  (Same IP: same upstream ISP/router, or traffic is leaking out of one adapter.)" } else { "" }
        );
        return Ok(());
    }

    let url = args.iter().find(|a| a.starts_with("http")).ok_or_else(|| anyhow::anyhow!("missing URL"))?;
    let streams: usize = arg(&args, "--streams").and_then(|s| s.parse().ok()).unwrap_or(4);
    // --default-route: one lane through whatever the OS picks (e.g. behind a kill-switch VPN).
    let lanes: Vec<Lane> = if args.iter().any(|a| a == "--default-route") {
        vec![Lane::new(Route::system_default(), streams)]
    } else {
        adapters.iter().map(|a| Lane::new(Route::from_adapter(a), streams)).collect()
    };
    let spec = RequestSpec::new(url.parse()?);

    let info = scheduler::probe(&spec, &lanes).await?;
    let out = arg(&args, "--out").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(info.file_name.clone().unwrap_or_else(|| "download.bin".into()))
    });
    println!(
        "\n{} -> {}\n  size {}  ranges {}  etag {}",
        info.final_url,
        out.display(),
        info.total.map(|t| human(t as f64)).unwrap_or("unknown".into()),
        info.ranges,
        info.etag.as_deref().unwrap_or("-")
    );

    let opts = Options { checksum: arg(&args, "--sha256").and_then(|h| Checksum::parse(&format!("sha256:{h}"))), ..Default::default() };
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        c2.cancel();
    });

    let t = Instant::now();
    let result = scheduler::download(
        spec,
        out.clone(),
        lanes,
        opts,
        Some(info),
        |p| {
            let pct = p.total.map(|t| p.downloaded as f64 * 100.0 / t.max(1) as f64).unwrap_or(0.0);
            let lanes: Vec<String> = p
                .lanes
                .iter()
                .map(|l| format!("{} {}/s x{} {:?}", l.label, human(l.speed_bps as f64), l.streams, l.state))
                .collect();
            eprint!("\r{pct:5.1}%  {}/s  | {}        ", human(p.speed_bps as f64), lanes.join(" | "));
        },
        cancel,
    )
    .await;
    eprintln!();

    match result {
        Ok(o) => {
            let secs = t.elapsed().as_secs_f64();
            println!(
                "Done: {} in {secs:.1}s = {}/s average (resumed {})",
                human(o.size as f64),
                human((o.size - o.resumed_bytes) as f64 / secs),
                human(o.resumed_bytes as f64)
            );
            println!("SHA-256 {}", sha256_file(&o.path)?);
        }
        Err(e) => {
            println!("Failed: {e}  (run again to resume)");
            std::process::exit(1);
        }
    }
    Ok(())
}

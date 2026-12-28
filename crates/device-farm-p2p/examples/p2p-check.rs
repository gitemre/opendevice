//! Live, read-only network check. No pairing codes, UPnP or device access.
use device_farm_p2p::{DhtNode, candidates::stun_servers_for, stun::query_first_stun};
use std::{
    process::ExitCode,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

#[tokio::main]
async fn main() -> std::io::Result<ExitCode> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let mut mapped = Vec::new();
    // Use the very same socket when comparing different destinations.
    for (index, server) in stun_servers_for(None).iter().enumerate() {
        let start = Instant::now();
        let result = query_first_stun(
            &socket,
            std::slice::from_ref(server),
            Duration::from_millis(1100),
        )
        .await;
        let state = if let Some(addr) = result {
            mapped.push(addr);
            "reply"
        } else {
            "no reply"
        };
        println!(
            "STUN #{} {state} ({} ms)",
            index + 1,
            start.elapsed().as_millis()
        );
    }
    if mapped.len() >= 2 {
        if mapped.windows(2).all(|pair| pair[0] == pair[1]) {
            println!("Same UDP mapping at all responding destinations.");
        } else {
            println!("UDP mapping varied by destination. Published ports may be unreachable.");
        }
    }
    let start = Instant::now();
    let joined = DhtNode::global()
        .map_err(std::io::Error::other)?
        .ensure_bootstrapped()
        .await;
    let state = if joined { "reachable" } else { "unreachable" };
    println!("DHT bootstrap {state} ({} ms)", start.elapsed().as_millis());
    if joined && !mapped.is_empty() {
        println!("Discovery available. Peer-to-peer reachability still depends on both networks.");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("Check UDP, DNS, firewall, VPN and configured endpoints.");
        Ok(ExitCode::FAILURE)
    }
}

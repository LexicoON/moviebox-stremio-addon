//! BEP-15 (UDP) and HTTP tracker scrape: ask trackers for seeders/leechers of an info-hash
//! without joining the swarm. Cheap second-opinion filter used after the metadata preflight
//! for torrents beyond the probe budget.

use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

/// Maximum (seeders, leechers) reported by any tracker that answered within `timeout`.
pub async fn scrape_trackers(
    client: &reqwest::Client,
    hash_hex: &str,
    trackers: &[String],
    timeout: Duration,
) -> Option<(u32, u32)> {
    let hash = hex::decode(hash_hex).ok()?;
    if hash.len() != 20 {
        return None;
    }
    let mut hash_arr = [0u8; 20];
    hash_arr.copy_from_slice(&hash);
    let futs = trackers.iter().map(|tr| {
        let tr = tr.clone();
        let client = client.clone();
        async move {
            tokio::time::timeout(timeout, scrape_one(&client, &tr, &hash_arr))
                .await
                .ok()
                .flatten()
        }
    });
    let results = futures_util::future::join_all(futs).await;
    let mut best: Option<(u32, u32)> = None;
    for r in results.into_iter().flatten() {
        best = Some(match best {
            Some((s, l)) if s >= r.0 => (s, l),
            _ => r,
        });
    }
    best
}

async fn scrape_one(client: &reqwest::Client, tracker: &str, hash: &[u8; 20]) -> Option<(u32, u32)> {
    if tracker.starts_with("udp://") {
        scrape_udp(tracker, hash).await
    } else if tracker.starts_with("http://") || tracker.starts_with("https://") {
        scrape_http(client, tracker, hash).await
    } else {
        None
    }
}

async fn scrape_udp(tracker: &str, hash: &[u8; 20]) -> Option<(u32, u32)> {
    let addr_str = tracker.trim_start_matches("udp://").split('/').next()?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(addr_str).await.ok()?.collect();
    let addr = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .copied()
        .or_else(|| addrs.first().copied())?;
    let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let sock = UdpSocket::bind(bind).await.ok()?;
    sock.connect(addr).await.ok()?;

    // connect request (BEP-15)
    let tid1: u32 = rand::random();
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(&0x41727101980u64.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes());
    req.extend_from_slice(&tid1.to_be_bytes());
    sock.send(&req).await.ok()?;
    let mut buf = [0u8; 1024];
    let n = sock.recv(&mut buf).await.ok()?;
    if n < 16 {
        return None;
    }
    let action = u32::from_be_bytes(buf[0..4].try_into().ok()?);
    let tid = u32::from_be_bytes(buf[4..8].try_into().ok()?);
    if action != 0 || tid != tid1 {
        return None;
    }
    let conn_id = u64::from_be_bytes(buf[8..16].try_into().ok()?);

    // scrape request
    let tid2: u32 = rand::random();
    let mut sreq = Vec::with_capacity(36);
    sreq.extend_from_slice(&conn_id.to_be_bytes());
    sreq.extend_from_slice(&2u32.to_be_bytes());
    sreq.extend_from_slice(&tid2.to_be_bytes());
    sreq.extend_from_slice(hash);
    sock.send(&sreq).await.ok()?;
    let n2 = sock.recv(&mut buf).await.ok()?;
    if n2 < 8 + 12 {
        return None;
    }
    let a2 = u32::from_be_bytes(buf[0..4].try_into().ok()?);
    let t2 = u32::from_be_bytes(buf[4..8].try_into().ok()?);
    if a2 != 2 || t2 != tid2 {
        return None;
    }
    let seeders = u32::from_be_bytes(buf[8..12].try_into().ok()?);
    let leechers = u32::from_be_bytes(buf[16..20].try_into().ok()?);
    Some((seeders, leechers))
}

async fn scrape_http(client: &reqwest::Client, tracker: &str, hash: &[u8; 20]) -> Option<(u32, u32)> {
    let scrape_url = if tracker.contains("/announce") {
        tracker.replacen("/announce", "/scrape", 1)
    } else {
        format!("{}/scrape", tracker.trim_end_matches('/'))
    };
    let mut enc = String::with_capacity(60);
    for b in hash {
        enc.push_str(&format!("%{:02x}", b));
    }
    let sep = if scrape_url.contains('?') { '&' } else { '?' };
    let url = format!("{scrape_url}{sep}info_hash={enc}");
    let resp = client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    parse_scrape_bencode(&bytes)
}

/// Extracts `complete` (seeders) and `incomplete` (leechers) from a bencoded scrape response.
pub fn parse_scrape_bencode(bytes: &[u8]) -> Option<(u32, u32)> {
    let find_num = |key: &str| -> Option<u32> {
        let pat = format!("{}i", key);
        let pos = bytes.windows(pat.len()).position(|w| w == pat.as_bytes())?;
        let rest = &bytes[pos + pat.len()..];
        let end = rest.iter().position(|&c| c == b'e')?;
        std::str::from_utf8(&rest[..end]).ok()?.parse::<u32>().ok()
    };
    let seeders = find_num("8:complete")?;
    let leechers = find_num("10:incomplete").unwrap_or(0);
    Some((seeders, leechers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_scrape_response() {
        let raw = b"d5:filesd20:01234567890123456789d8:completei12e10:incompletei3eeee";
        assert_eq!(parse_scrape_bencode(raw), Some((12, 3)));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_scrape_bencode(b"<html>error</html>"), None);
    }
}

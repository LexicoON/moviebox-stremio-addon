//! Phone diagnostics for `/health` collected through Shizuku's `rish` (shell uid 2000) when
//! available: thermal status/sensors, battery, CPU frequencies. Cached 30 s so `/health` stays fast.

use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

static CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
const CACHE_TTL: Duration = Duration::from_secs(30);

pub async fn snapshot() -> Value {
    if let Ok(guard) = CACHE.lock() {
        if let Some((at, val)) = guard.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return val.clone();
            }
        }
    }
    let fresh = collect().await;
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

async fn collect() -> Value {
    let home = std::env::var("HOME").unwrap_or_default();
    let rish = format!("{home}/rish");
    if !std::path::Path::new(&rish).exists() {
        return json!({ "available": false });
    }
    let script = concat!(
        "dumpsys thermalservice | grep -E \"Thermal Status|mName=AP|mName=SKIN|mName=BAT|mName=CP\" | head -8\n",
        "dumpsys battery | grep -E \"level|temperature:|status:\"\n",
        "cat /sys/devices/system/cpu/cpu6/cpufreq/scaling_cur_freq 2>/dev/null\n",
        "cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq 2>/dev/null\n",
    );
    let mut child = match tokio::process::Command::new(&rish)
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return json!({ "available": false }),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes()).await;
        drop(stdin);
    }
    let output = match tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        _ => return json!({ "available": false }),
    };
    let text = String::from_utf8_lossy(&output.stdout);

    let mut thermal_status: Option<i64> = None;
    let mut ap_temp: Option<f64> = None;
    let mut cp_temp: Option<f64> = None;
    let mut skin_temp: Option<f64> = None;
    let mut bat_level: Option<i64> = None;
    let mut bat_temp: Option<f64> = None;
    let mut bat_charging: Option<bool> = None;
    let mut freqs: Vec<u64> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Thermal Status:") {
            thermal_status = rest.trim().parse().ok();
        } else if line.contains("mName=AP") {
            ap_temp = extract_temp(line);
        } else if line.contains("mName=CP") {
            cp_temp = extract_temp(line);
        } else if line.contains("mName=SKIN") {
            skin_temp = extract_temp(line);
        } else if let Some(rest) = line.strip_prefix("level:") {
            bat_level = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("temperature:") {
            bat_temp = rest.trim().parse::<f64>().ok().map(|t| (t / 10.0 * 10.0).round() / 10.0);
        } else if let Some(rest) = line.strip_prefix("status:") {
            bat_charging = rest.trim().parse::<i64>().ok().map(|s| s == 2 || s == 5);
        } else if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() {
            if let Ok(khz) = line.parse::<u64>() {
                freqs.push(khz / 1000);
            }
        }
    }
    json!({
        "available": true,
        "thermalStatus": thermal_status,
        "apTempC": ap_temp,
        "cpTempC": cp_temp,
        "skinTempC": skin_temp,
        "batteryLevel": bat_level,
        "batteryTempC": bat_temp,
        "charging": bat_charging,
        "bigCoreMhz": freqs.first(),
        "littleCoreMhz": freqs.get(1),
    })
}

fn extract_temp(line: &str) -> Option<f64> {
    let rest = line.split("mValue=").nth(1)?;
    let val = rest.split(',').next()?.trim().parse::<f64>().ok()?;
    Some(val)
}

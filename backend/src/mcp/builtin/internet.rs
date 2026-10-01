use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

const MAX_BYTES: u64 = 128 * 1024 * 1024;

pub async fn execute(args: Value, cancel: CancellationToken) -> Result<Value> {
    let mut result = json!({"timestamp_ms":crate::storage::now_ms(),"summary":{"wan_available":false,"local_available":false}});
    if args["include_wan"].as_bool().unwrap_or(true) && !cancel.is_cancelled() {
        let wan = wan_test(&args, &cancel).await?;
        result["summary"]["wan_available"] = wan["available"].clone();
        result["wan"] = wan;
    }
    if args["include_local"].as_bool().unwrap_or(true) && !cancel.is_cancelled() {
        let local = tokio::select! {biased;
            _=cancel.cancelled()=>json!({"available":false,"error":"Loopback benchmark cancelled"}),
            result=timeout(Duration::from_secs(30),local_test(&args))=>match result {
                Ok(Ok(result))=>result,
                Ok(Err(error))=>json!({"available":false,"error":error.to_string()}),
                Err(_)=>json!({"available":false,"error":"Loopback benchmark timed out"}),
            },
        };
        result["summary"]["local_available"] = local["available"].clone();
        result["local"] = local;
    }
    if cancel.is_cancelled() {
        result["cancelled"] = json!(true);
    }
    Ok(result)
}

fn integer(args: &Value, key: &str, fallback: u64, min: u64, max: u64) -> u64 {
    args[key].as_u64().unwrap_or(fallback).clamp(min, max)
}

fn statistics(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({"unit":"ms","samples":[],"available":false});
    }
    let average = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| (value - average).powi(2))
        .sum::<f64>()
        / values.len() as f64;
    let jitter = if values.len() > 1 {
        values
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .sum::<f64>()
            / (values.len() - 1) as f64
    } else {
        0.0
    };
    json!({"unit":"ms","samples":values,"available":true,"count":values.len(),
        "min":values.iter().copied().reduce(f64::min),"max":values.iter().copied().reduce(f64::max),
        "average":average,"stddev":variance.sqrt(),"jitter":jitter})
}

struct HttpTiming {
    success: bool,
    status: u16,
    elapsed_ms: f64,
    bytes: u64,
    error: Option<String>,
}

async fn measure_http(
    client: &Client,
    url: &str,
    upload: Option<u64>,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> HttpTiming {
    let start = Instant::now();
    let transferred = Arc::new(AtomicU64::new(0));
    let transferred_copy = transferred.clone();
    let mut status = 0;
    let operation = async {
        let request = if let Some(bytes) = upload {
            let body = stream::unfold(
                (bytes, transferred_copy),
                |(remaining, transferred)| async move {
                    if remaining == 0 {
                        return None;
                    }
                    let size = remaining.min(16 * 1024);
                    transferred.fetch_add(size, Ordering::Relaxed);
                    Some((
                        Ok::<_, std::io::Error>(vec![b'x'; size as usize]),
                        (remaining - size, transferred),
                    ))
                },
            );
            client
                .post(url)
                .header(reqwest::header::CONTENT_LENGTH, bytes)
                .body(reqwest::Body::wrap_stream(body))
        } else {
            client.get(url)
        };
        let response = request
            .timeout(Duration::from_millis(timeout_ms))
            .send()
            .await?;
        status = response.status().as_u16();
        ensure!((200..400).contains(&status), "HTTP {status}");
        let mut chunks = response.bytes_stream();
        let mut response_bytes = 0u64;
        while let Some(chunk) = chunks.next().await {
            response_bytes = response_bytes
                .checked_add(chunk?.len() as u64)
                .context("Download byte count overflow")?;
            ensure!(
                response_bytes <= MAX_BYTES,
                "HTTP probe exceeded the 128 MiB limit"
            );
            if upload.is_none() {
                transferred.store(response_bytes, Ordering::Relaxed);
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {biased;
        _=cancel.cancelled()=>Err(anyhow::anyhow!("Internet test cancelled")),
        result=operation=>result,
    };
    HttpTiming {
        success: result.is_ok(),
        status,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        bytes: transferred.load(Ordering::Relaxed),
        error: result.err().map(|error| error.to_string()),
    }
}

fn throughput(success: bool, bytes: u64, elapsed_ms: f64, error: Option<&str>) -> Value {
    let mut result = json!({"available":success,"bytes":bytes,"elapsed_ms":elapsed_ms});
    if success && elapsed_ms > 0.0 {
        result["mbps"] = json!(bytes as f64 * 8.0 / elapsed_ms / 1000.0);
    } else if let Some(error) = error {
        result["error"] = json!(error);
    }
    result
}

fn http_throughput(timing: &HttpTiming, url: &str) -> Value {
    let mut result = throughput(
        timing.success,
        timing.bytes,
        timing.elapsed_ms,
        timing.error.as_deref(),
    );
    if timing.status > 0 {
        result["http_status"] = json!(timing.status);
    }
    result["url"] = json!(url);
    result
}

async fn wan_test(args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let samples = integer(args, "latency_samples", 5, 1, 20);
    let timeout_ms = integer(args, "http_timeout_ms", 8000, 1000, 30000);
    let download_bytes = integer(args, "wan_download_bytes", 8 * 1024 * 1024, 1024, MAX_BYTES);
    let upload_bytes = integer(args, "wan_upload_bytes", 2 * 1024 * 1024, 1024, MAX_BYTES);
    let latency_url = args["wan_latency_url"]
        .as_str()
        .unwrap_or("https://www.gstatic.com/generate_204");
    let default_download = format!("https://speed.cloudflare.com/__down?bytes={download_bytes}");
    let download_url = args["wan_download_url"]
        .as_str()
        .unwrap_or(&default_download);
    let upload_url = args["wan_upload_url"]
        .as_str()
        .unwrap_or("https://speed.cloudflare.com/__up");
    let client = Client::builder()
        .connect_timeout(Duration::from_millis(timeout_ms.min(3000)))
        .user_agent("mimir-internet-test/1.0")
        .build()?;
    let mut latencies = Vec::new();
    let mut errors = Vec::new();
    for _ in 0..samples {
        if cancel.is_cancelled() {
            break;
        }
        let timing = measure_http(&client, latency_url, None, timeout_ms, cancel).await;
        if timing.success {
            latencies.push(timing.elapsed_ms);
        } else if let Some(error) = timing.error {
            errors.push(error);
        }
    }
    let stats = statistics(&latencies);
    let mut wan = json!({"available":!latencies.is_empty(),"latency_ms":stats,"jitter_ms":stats["jitter"],
        "latency_url":latency_url,"method":"HTTPS probes to configurable endpoints"});
    if !cancel.is_cancelled() && !latencies.is_empty() {
        let timing = measure_http(&client, download_url, None, timeout_ms, cancel).await;
        wan["download"] = http_throughput(&timing, download_url);
    }
    if !cancel.is_cancelled() && !latencies.is_empty() {
        let timing =
            measure_http(&client, upload_url, Some(upload_bytes), timeout_ms, cancel).await;
        wan["upload"] = http_throughput(&timing, upload_url);
    }
    if !errors.is_empty() {
        wan["connectivity_errors"] = json!(errors);
    }
    Ok(wan)
}

async fn local_server(listener: TcpListener) -> Result<()> {
    let (mut client, _) = listener.accept().await?;
    let mut buffer = vec![b'l'; 64 * 1024];
    loop {
        match client.read_u8().await? {
            b'Q' => break,
            b'P' => client.write_u8(b'p').await?,
            command @ (b'D' | b'U') => {
                let mut remaining = client.read_u64().await?;
                ensure!(remaining <= MAX_BYTES, "Invalid loopback transfer size");
                while remaining > 0 {
                    let size = remaining.min(buffer.len() as u64) as usize;
                    if command == b'D' {
                        client.write_all(&buffer[..size]).await?;
                    } else {
                        client.read_exact(&mut buffer[..size]).await?;
                    }
                    remaining -= size as u64;
                }
                if command == b'U' {
                    client.write_u8(b'u').await?;
                }
            }
            _ => bail!("Invalid loopback benchmark command"),
        }
    }
    Ok(())
}

async fn local_test(args: &Value) -> Result<Value> {
    let samples = integer(args, "local_latency_samples", 5, 1, 20);
    let bytes = integer(args, "local_test_bytes", 32 * 1024 * 1024, 1024, MAX_BYTES);
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let client = async {
        let mut client = TcpStream::connect(address).await?;
        client.set_nodelay(true)?;
        let mut latencies = Vec::new();
        for _ in 0..samples {
            let start = Instant::now();
            client.write_u8(b'P').await?;
            ensure!(
                client.read_u8().await? == b'p',
                "Invalid loopback latency reply"
            );
            latencies.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let mut buffer = vec![b'c'; 64 * 1024];
        client.write_u8(b'D').await?;
        client.write_u64(bytes).await?;
        let start = Instant::now();
        let mut remaining = bytes;
        while remaining > 0 {
            let size = remaining.min(buffer.len() as u64) as usize;
            client.read_exact(&mut buffer[..size]).await?;
            remaining -= size as u64;
        }
        let download = throughput(true, bytes, start.elapsed().as_secs_f64() * 1000.0, None);
        client.write_u8(b'U').await?;
        client.write_u64(bytes).await?;
        let start = Instant::now();
        let mut remaining = bytes;
        while remaining > 0 {
            let size = remaining.min(buffer.len() as u64) as usize;
            client.write_all(&buffer[..size]).await?;
            remaining -= size as u64;
        }
        ensure!(
            client.read_u8().await? == b'u',
            "Invalid loopback upload acknowledgement"
        );
        let upload = throughput(true, bytes, start.elapsed().as_secs_f64() * 1000.0, None);
        client.write_u8(b'Q').await?;
        let stats = statistics(&latencies);
        Ok::<_, anyhow::Error>(
            json!({"available":true,"latency_ms":stats,"jitter_ms":stats["jitter"],
            "download":download,"upload":upload,"method":"TCP loopback benchmark on 127.0.0.1"}),
        )
    };
    let (_, result) = tokio::try_join!(local_server(listener), client)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn loopback_measures_real_bidirectional_bytes() {
        let result = execute(
            json!({"include_wan":false,"local_test_bytes":65536,"local_latency_samples":3}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["summary"]["local_available"], true);
        assert_eq!(result["local"]["download"]["bytes"], 65536);
        assert_eq!(result["local"]["upload"]["bytes"], 65536);
        assert_eq!(result["local"]["latency_ms"]["count"], 3);
    }
    #[test]
    fn statistics_preserve_latency_jitter() {
        let result = statistics(&[1.0, 2.0, 4.0]);
        assert_eq!(result["min"], 1.0);
        assert_eq!(result["max"], 4.0);
        assert_eq!(result["jitter"], 1.5);
        assert!(!statistics(&[])["available"].as_bool().unwrap());
    }
}

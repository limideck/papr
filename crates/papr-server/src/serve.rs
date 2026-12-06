//! Accept loop with the availability guards this deployment needs.
//!
//! `axum::serve` hands every accepted socket to hyper with no idle timeout and
//! no connection budget. On the production box papr listens on a public port
//! with no reverse proxy in front, so every browser tab, crawler and scanner
//! keeps a file descriptor until *the client* decides to close it. Idle
//! keep-alive sockets were observed sitting in ESTABLISHED for 40+ minutes;
//! over ~2 days they walked the process into `RLIMIT_NOFILE` and the listener
//! started answering `accept: No file descriptors available (os error 24)`
//! while systemd still reported `active (running)` — a silent outage.
//!
//! Three guards, cheapest first:
//!
//! 1. **Idle reaping** — `header_read_timeout` closes a keep-alive connection
//!    that does not start a new request within `PAPR_HTTP_IDLE_SECS` (30s).
//!    An active response (SSE included) is never touched by this timer.
//! 2. **Connection budget** — at most `PAPR_HTTP_MAX_CONN` (512) concurrent
//!    sockets. Past that we drop the socket immediately instead of queueing it
//!    until the kernel runs out of descriptors.
//! 3. **FD watchdog** — samples `/proc/self/fd` and warns at 70% of the soft
//!    limit. At 85% the process exits on purpose so systemd restarts it: a
//!    five-second restart beats a two-day zombie that accepts nothing.
//!
//! The `LimitNOFILE` bump alone is not a fix — it only moves the cliff.

use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as ConnBuilder;
use hyper_util::service::TowerToHyperService;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

const DEFAULT_IDLE_SECS: u64 = 30;
const DEFAULT_MAX_CONN: usize = 512;
const DEFAULT_FD_WARN_PCT: u64 = 70;
const DEFAULT_FD_EXIT_PCT: u64 = 85;
const FD_SAMPLE_SECS: u64 = 30;

/// Sockets refused because the connection budget was full.
static SHED: AtomicU64 = AtomicU64::new(0);

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Serve `app` on `listener` until the process is signalled.
pub async fn serve(listener: TcpListener, app: Router) -> anyhow::Result<()> {
    let idle_secs = env_u64("PAPR_HTTP_IDLE_SECS", DEFAULT_IDLE_SECS).clamp(5, 3600);
    let max_conn = env_u64("PAPR_HTTP_MAX_CONN", DEFAULT_MAX_CONN as u64).clamp(16, 8192) as usize;
    let budget = Arc::new(Semaphore::new(max_conn));
    tracing::info!(
        idle_secs,
        max_conn,
        "http: idle reaping + connection budget enabled"
    );
    spawn_fd_watchdog();

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                // EMFILE/ENFILE land here. Back off instead of hot-spinning.
                tracing::warn!("accept error: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let permit = match budget.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let n = SHED.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 100 == 1 {
                    tracing::warn!(shed_total = n, max_conn, "connection budget full, shedding");
                }
                drop(stream);
                continue;
            }
        };
        let svc = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let io = TokioIo::new(stream);
            let mut builder = ConnBuilder::new(TokioExecutor::new());
            builder
                .http1()
                .header_read_timeout(Duration::from_secs(idle_secs))
                .timer(TokioTimer::new())
                .keep_alive(true);
            // Long-lived SSE never completes a header read, so the h1 timer is
            // enough; h2 gets an active keep-alive probe instead.
            builder
                .http2()
                .keep_alive_interval(Some(Duration::from_secs(30)))
                .keep_alive_timeout(Duration::from_secs(30))
                .timer(TokioTimer::new());
            if let Err(e) = builder.serve_connection(io, svc).await {
                let msg = e.to_string();
                // Clients hanging up mid-request is routine, not an error.
                if !msg.contains("connection closed") && !msg.contains("reset by peer") {
                    tracing::debug!(%peer, "connection ended: {msg}");
                }
            }
        });
    }
}

/// Sample the process's descriptor usage; escalate before `accept` starts
/// failing. Linux-only: other targets keep the counters but skip the check.
fn spawn_fd_watchdog() {
    let warn_pct = env_u64("PAPR_FD_WARN_PCT", DEFAULT_FD_WARN_PCT).clamp(10, 95);
    let exit_pct = env_u64("PAPR_FD_EXIT_PCT", DEFAULT_FD_EXIT_PCT).clamp(warn_pct + 1, 99);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(FD_SAMPLE_SECS)).await;
            let (used, soft) = match fd_usage() {
                Some(v) => v,
                None => continue,
            };
            let pct = used.saturating_mul(100) / soft.max(1);
            if pct >= exit_pct {
                tracing::error!(
                    used,
                    soft,
                    pct,
                    shed = SHED.load(Ordering::Relaxed),
                    "file descriptors near the limit — restarting to guarantee the service answers"
                );
                std::process::exit(1);
            } else if pct >= warn_pct {
                tracing::warn!(
                    used,
                    soft,
                    pct,
                    shed = SHED.load(Ordering::Relaxed),
                    "file descriptor use is high"
                );
            } else {
                tracing::debug!(used, soft, pct, "fd usage");
            }
        }
    });
}

#[cfg(target_os = "linux")]
fn fd_usage() -> Option<(u64, u64)> {
    let used = std::fs::read_dir("/proc/self/fd").ok()?.count() as u64;
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let soft = limits
        .lines()
        .find(|l| l.starts_with("Max open files"))?
        .split_whitespace()
        .nth(3)?
        .parse::<u64>()
        .ok()?;
    Some((used, soft))
}

#[cfg(not(target_os = "linux"))]
fn fd_usage() -> Option<(u64, u64)> {
    None
}
use crate::config::SecurityConfig;
use dashmap::DashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct RateWindow {
    window_start: Instant,
    count: u32,
}

/// Lock-free per-IP connection rate limiter and concurrent connection tracker.
pub struct ConnectionGuard {
    active_per_ip: DashMap<IpAddr, usize>,
    rate_per_ip: DashMap<IpAddr, RateWindow>,
    config: SecurityConfig,
}

/// RAII lease that automatically decrements the per-IP active connection counter on drop.
pub struct ConnectionLease {
    guard: Arc<ConnectionGuard>,
    ip: IpAddr,
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        if let Some(mut entry) = self.guard.active_per_ip.get_mut(&self.ip) {
            if *entry <= 1 {
                drop(entry);
                self.guard.active_per_ip.remove(&self.ip);
            } else {
                *entry -= 1;
            }
        }
    }
}

impl ConnectionGuard {
    pub fn new(config: SecurityConfig) -> Arc<Self> {
        Arc::new(Self {
            active_per_ip: DashMap::new(),
            rate_per_ip: DashMap::new(),
            config,
        })
    }

    /// Attempts to admit a new TCP connection from `ip`.
    /// Returns `None` if rate-limited or if concurrent connection cap is exceeded.
    pub fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionLease> {
        // 1. Per-second rate limit check
        if self.config.connections_per_second_per_ip > 0 {
            let now = Instant::now();
            let mut rate = self.rate_per_ip.entry(ip).or_insert(RateWindow {
                window_start: now,
                count: 0,
            });
            if now.duration_since(rate.window_start) >= Duration::from_secs(1) {
                rate.window_start = now;
                rate.count = 1;
            } else {
                if rate.count >= self.config.connections_per_second_per_ip {
                    return None;
                }
                rate.count += 1;
            }
        }

        // 2. Concurrent active connection cap per IP
        if self.config.max_connections_per_ip > 0 {
            let mut active = self.active_per_ip.entry(ip).or_insert(0);
            if *active >= self.config.max_connections_per_ip {
                return None;
            }
            *active += 1;
        }

        Some(ConnectionLease {
            guard: Arc::clone(self),
            ip,
        })
    }

    /// Periodic cleanup of stale rate-limit windows to bound memory under DDoS.
    pub fn purge_stale_rate_windows(&self) {
        let now = Instant::now();
        self.rate_per_ip
            .retain(|_, w| now.duration_since(w.window_start) < Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn enforces_max_concurrent_connections_per_ip() {
        let guard = ConnectionGuard::new(SecurityConfig {
            max_connections_per_ip: 2,
            connections_per_second_per_ip: 100,
            ..Default::default()
        });
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let l1 = guard.try_acquire(ip);
        let l2 = guard.try_acquire(ip);
        assert!(l1.is_some());
        assert!(l2.is_some());
        assert!(guard.try_acquire(ip).is_none());
        drop(l1);
        assert!(guard.try_acquire(ip).is_some());
    }

    #[test]
    fn enforces_rate_limit_per_ip() {
        let guard = ConnectionGuard::new(SecurityConfig {
            max_connections_per_ip: 100,
            connections_per_second_per_ip: 2,
            ..Default::default()
        });
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert!(guard.try_acquire(ip).is_some());
        assert!(guard.try_acquire(ip).is_some());
        assert!(guard.try_acquire(ip).is_none());
    }
}

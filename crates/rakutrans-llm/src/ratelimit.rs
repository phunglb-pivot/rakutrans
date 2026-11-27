//! Adaptive sliding-window rate limiter (RPM / TPM / min interval / 429 cooldown /
//! dynamic concurrency throttling) with instant async cancellation.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakutrans_core::{RakuTransError, Result};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const RATE_WINDOW_SECS: f64 = 60.0;
const RATE_WINDOW_PADDING_S: f64 = 0.05;
const RATE_RECOVERY_IDLE_S: f64 = 180.0;
const MAX_ADAPTIVE_FLOOR_S: f64 = 10.0;
const MAX_ADAPTIVE_INTERVAL_S: f64 = 30.0;
const CONSECUTIVE_OK_FOR_PACE_DECAY: u32 = 5;
const CONSECUTIVE_OK_FOR_CONCURRENCY_INC: u32 = 8;
const PACE_DECAY_FACTOR: f64 = 0.90;

#[derive(Debug, Clone, Copy)]
pub struct RateLimitSettings {
    pub max_concurrent_requests: usize,
    pub min_request_interval_secs: f64,
    pub rpm_limit: usize,
    pub tpm_limit: u64,
}

#[derive(Debug)]
struct LimiterState {
    configured_max_workers: usize,
    rpm_limit: usize,
    tpm_limit: u64,
    base_min_interval: f64,
    min_interval: f64,
    session_min_interval_floor: f64,
    effective_concurrency: usize,
    active_requests: usize,
    consecutive_successes: u32,
    rate_limit_hits: u32,
    cooldown_until: Option<Instant>,
    next_dispatch_at: Option<Instant>,
    last_request_at: Option<Instant>,
    request_history: VecDeque<(Instant, u64)>,
}

impl LimiterState {
    fn new(settings: RateLimitSettings) -> Self {
        let max_workers = settings.max_concurrent_requests.max(1);
        let base_interval = settings.min_request_interval_secs.max(0.0);
        Self {
            configured_max_workers: max_workers,
            rpm_limit: settings.rpm_limit,
            tpm_limit: settings.tpm_limit,
            base_min_interval: base_interval,
            min_interval: base_interval,
            session_min_interval_floor: base_interval,
            effective_concurrency: max_workers,
            active_requests: 0,
            consecutive_successes: 0,
            rate_limit_hits: 0,
            cooldown_until: None,
            next_dispatch_at: None,
            last_request_at: None,
            request_history: VecDeque::new(),
        }
    }

    fn prune_window(&mut self, now: Instant) {
        let window = Duration::from_secs_f64(RATE_WINDOW_SECS);
        while let Some(&(ts, _)) = self.request_history.front() {
            if now.saturating_duration_since(ts) >= window {
                self.request_history.pop_front();
            } else {
                break;
            }
        }
    }

    fn compute_window_wait(&self, now: Instant, estimated_tokens: u64) -> Duration {
        let window_reset = Duration::from_secs_f64(RATE_WINDOW_SECS + RATE_WINDOW_PADDING_S);
        let mut wait_for = Duration::ZERO;

        if self.rpm_limit > 0 && self.request_history.len() >= self.rpm_limit {
            let idx = self.request_history.len() - self.rpm_limit;
            let oldest_ts = self.request_history[idx].0;
            let expires = oldest_ts + window_reset;
            if expires > now {
                wait_for = wait_for.max(expires - now);
            }
        }

        if self.tpm_limit > 0 && estimated_tokens > 0 {
            let used_tokens: u64 = self.request_history.iter().map(|(_, t)| *t).sum();
            if used_tokens > 0 && used_tokens.saturating_add(estimated_tokens) > self.tpm_limit {
                let excess = used_tokens.saturating_add(estimated_tokens) - self.tpm_limit;
                let mut reclaimed = 0u64;
                for &(ts, tok) in &self.request_history {
                    reclaimed = reclaimed.saturating_add(tok);
                    if reclaimed >= excess {
                        let expires = ts + window_reset;
                        if expires > now {
                            wait_for = wait_for.max(expires - now);
                        }
                        break;
                    }
                }
            }
        }

        wait_for
    }
}

/// RAII guard releasing an active concurrency slot on drop.
pub struct ConcurrencyGuard {
    limiter: Arc<AdaptiveRateLimiter>,
}

impl Drop for ConcurrencyGuard {
    fn drop(&mut self) {
        let mut guard = self.limiter.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_requests = guard.active_requests.saturating_sub(1);
        drop(guard);
        self.limiter.notify.notify_waiters();
    }
}

/// Async sliding-window + adaptive concurrency rate limiter shared across concurrent batches.
#[derive(Debug)]
pub struct AdaptiveRateLimiter {
    state: Mutex<LimiterState>,
    notify: Notify,
}

impl AdaptiveRateLimiter {
    pub fn new(settings: RateLimitSettings) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(LimiterState::new(settings)),
            notify: Notify::new(),
        })
    }

    pub fn sync_settings(&self, settings: RateLimitSettings) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = st.active_requests;
        *st = LimiterState::new(settings);
        st.active_requests = active;
        drop(st);
        self.notify.notify_waiters();
    }

    pub fn effective_concurrency(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective_concurrency
    }

    pub fn current_min_interval(&self) -> f64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .min_interval
    }

    /// Acquires a bounded in-flight concurrency slot, respecting cancellation immediately.
    pub async fn acquire_concurrency(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<ConcurrencyGuard> {
        loop {
            if cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }
            let notified = self.notify.notified();
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let allowed = st
                    .effective_concurrency
                    .min(st.configured_max_workers)
                    .max(1);
                if st.active_requests < allowed {
                    st.active_requests += 1;
                    return Ok(ConcurrencyGuard {
                        limiter: Arc::clone(self),
                    });
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(RakuTransError::Cancelled),
                _ = notified => {}
            }
        }
    }

    /// Waits for cooldown, dispatch pacing, and RPM/TPM sliding window availability.
    pub async fn acquire_request_slot(
        &self,
        estimated_tokens: u64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        loop {
            if cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            let wait_for = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();

                if let Some(last) = st.last_request_at
                    && now.saturating_duration_since(last)
                        > Duration::from_secs_f64(RATE_RECOVERY_IDLE_S)
                    && st.rate_limit_hits > 0
                {
                    st.rate_limit_hits = 0;
                    st.session_min_interval_floor = st.base_min_interval;
                    st.min_interval = st.base_min_interval;
                    st.effective_concurrency = st.configured_max_workers;
                }

                st.prune_window(now);
                let window_wait = st.compute_window_wait(now, estimated_tokens);
                let cooldown_wait = st
                    .cooldown_until
                    .filter(|&until| until > now)
                    .map_or(Duration::ZERO, |until| until - now);
                let pace_wait = st
                    .next_dispatch_at
                    .filter(|&next| next > now)
                    .map_or(Duration::ZERO, |next| next - now);

                let total_wait = window_wait.max(cooldown_wait).max(pace_wait);
                if total_wait.is_zero() {
                    st.next_dispatch_at = Some(now + Duration::from_secs_f64(st.min_interval));
                    st.last_request_at = Some(now);
                    if st.rpm_limit > 0 || st.tpm_limit > 0 {
                        st.request_history.push_back((now, estimated_tokens));
                    }
                    return Ok(());
                }
                total_wait
            };

            sleep_cancellable(wait_for, cancel).await?;
        }
    }

    /// Records a 429/529 rate-limit hit: sets shared cooldown, halves throughput, drops concurrency to 1.
    pub fn record_rate_limit(&self, delay: Duration) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let target = now + delay;
        st.cooldown_until = Some(match st.cooldown_until {
            Some(existing) => existing.max(target),
            None => target,
        });
        st.rate_limit_hits += 1;
        st.consecutive_successes = 0;
        st.effective_concurrency = 1;
        if st.rate_limit_hits == 1 {
            st.session_min_interval_floor = st.base_min_interval.clamp(1.0, MAX_ADAPTIVE_FLOOR_S);
        } else {
            st.session_min_interval_floor = (st.session_min_interval_floor * 1.5)
                .clamp(st.base_min_interval, MAX_ADAPTIVE_FLOOR_S);
        }
        st.min_interval =
            (st.min_interval * 2.0).clamp(st.session_min_interval_floor, MAX_ADAPTIVE_INTERVAL_S);
    }

    /// Clears cooldown timers after terminal exhaustion so subsequent runs start fresh.
    pub fn clear_cooldown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cooldown_until = None;
        st.next_dispatch_at = None;
    }

    /// Records a healthy response and gradually restores pacing and concurrency.
    pub fn record_success(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_successes += 1;
        if st.consecutive_successes >= CONSECUTIVE_OK_FOR_PACE_DECAY {
            st.min_interval =
                (st.min_interval * PACE_DECAY_FACTOR).max(st.session_min_interval_floor);
        }
        let should_notify = if st.effective_concurrency < st.configured_max_workers
            && st.consecutive_successes >= CONSECUTIVE_OK_FOR_CONCURRENCY_INC
        {
            st.effective_concurrency += 1;
            st.consecutive_successes = 0;
            true
        } else {
            false
        };
        drop(st);
        if should_notify {
            self.notify.notify_waiters();
        }
    }
}

/// Sleeps for `duration` while aborting immediately if `cancel` is triggered.
pub async fn sleep_cancellable(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(RakuTransError::Cancelled);
    }
    if duration.is_zero() {
        return Ok(());
    }
    tokio::select! {
        _ = cancel.cancelled() => Err(RakuTransError::Cancelled),
        _ = tokio::time::sleep(duration) => Ok(()),
    }
}

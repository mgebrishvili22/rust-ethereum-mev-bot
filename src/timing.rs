//! Performance Timing Module — Track ms spent in each pipeline stage
//!
//! Usage:
//!   let timer = Timer::new("strategy_eval");
//!   // ... do work ...
//!   timer.log(); // logs "[TIMING] strategy_eval: 12ms"

use std::time::Duration;
use quanta::Clock;
use tracing::info;
use once_cell::sync::Lazy;

static CLOCK: Lazy<Clock> = Lazy::new(Clock::new);

pub struct Timer {
    stage: &'static str,
    start: u64,
}

impl Timer {
    pub fn new(stage: &'static str) -> Self {
        Self {
            stage,
            start: CLOCK.raw(),
        }
    }

    pub fn elapsed_ms(&self) -> u128 {
        Duration::from_nanos(CLOCK.raw().saturating_sub(self.start)).as_millis()
    }

    pub fn elapsed_us(&self) -> u128 {
        Duration::from_nanos(CLOCK.raw().saturating_sub(self.start)).as_micros()
    }

    pub fn log(&self) {
        let ms = self.elapsed_ms();
        let us = self.elapsed_us();
        if ms > 0 {
            info!("[TIMING] {} = {}ms ({}μs)", self.stage, ms, us);
        } else {
            info!("[TIMING] {} = {}μs", self.stage, us);
        }
    }

    pub fn log_if_slow(&self, threshold_ms: u128) {
        let ms = self.elapsed_ms();
        if ms >= threshold_ms {
            info!(
                "[TIMING-SLOW] {} = {}ms (threshold: {}ms)",
                self.stage, ms, threshold_ms
            );
        }
    }
}

/// Global timing counters for periodic summary
pub struct TimingSummary {
    pub event_count: u64,
    pub total_event_ms: u128,
    pub max_event_ms: u128,
    pub strategy_eval_count: u64,
    pub total_strategy_ms: u128,
    pub max_strategy_ms: u128,
    pub funnel_count: u64,
    pub total_funnel_ms: u128,
    pub max_funnel_ms: u128,
    pub executor_count: u64,
    pub total_executor_ms: u128,
    pub max_executor_ms: u128,
}

impl TimingSummary {
    pub fn new() -> Self {
        Self {
            event_count: 0,
            total_event_ms: 0,
            max_event_ms: 0,
            strategy_eval_count: 0,
            total_strategy_ms: 0,
            max_strategy_ms: 0,
            funnel_count: 0,
            total_funnel_ms: 0,
            max_funnel_ms: 0,
            executor_count: 0,
            total_executor_ms: 0,
            max_executor_ms: 0,
        }
    }

    pub fn record_event(&mut self, ms: u128) {
        self.event_count += 1;
        self.total_event_ms += ms;
        if ms > self.max_event_ms {
            self.max_event_ms = ms;
        }
    }

    pub fn record_strategy_eval(&mut self, ms: u128) {
        self.strategy_eval_count += 1;
        self.total_strategy_ms += ms;
        if ms > self.max_strategy_ms {
            self.max_strategy_ms = ms;
        }
    }

    pub fn record_funnel(&mut self, ms: u128) {
        self.funnel_count += 1;
        self.total_funnel_ms += ms;
        if ms > self.max_funnel_ms {
            self.max_funnel_ms = ms;
        }
    }

    pub fn record_executor(&mut self, ms: u128) {
        self.executor_count += 1;
        self.total_executor_ms += ms;
        if ms > self.max_executor_ms {
            self.max_executor_ms = ms;
        }
    }

    pub fn log_summary(&self) {
        let avg_event = if self.event_count > 0 {
            self.total_event_ms / self.event_count as u128
        } else {
            0
        };
        let avg_strategy = if self.strategy_eval_count > 0 {
            self.total_strategy_ms / self.strategy_eval_count as u128
        } else {
            0
        };
        let avg_funnel = if self.funnel_count > 0 {
            self.total_funnel_ms / self.funnel_count as u128
        } else {
            0
        };
        let avg_executor = if self.executor_count > 0 {
            self.total_executor_ms / self.executor_count as u128
        } else {
            0
        };

        info!("[TIMING-SUMMARY] events={} avg={}ms max={}ms | strategy_eval={} avg={}ms max={}ms | funnel={} avg={}ms max={}ms | executor={} avg={}ms max={}ms",
            self.event_count, avg_event, self.max_event_ms,
            self.strategy_eval_count, avg_strategy, self.max_strategy_ms,
            self.funnel_count, avg_funnel, self.max_funnel_ms,
            self.executor_count, avg_executor, self.max_executor_ms,
        );
    }
}

impl Default for TimingSummary {
    fn default() -> Self {
        Self::new()
    }
}

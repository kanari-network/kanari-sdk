// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RAII timer for measuring durations.

use prometheus::Histogram;
use std::time::Instant;

/// RAII timer: records elapsed time to a histogram when dropped (or on
/// explicit [`Timer::observe_once`]). The histogram handle is cheaply cloned.
pub struct Timer {
    histogram: Histogram,
    started: Option<Instant>,
}

impl Timer {
    /// Start a timer that observes into `histogram` on drop.
    #[must_use]
    pub fn new(histogram: Histogram) -> Self {
        Self { histogram, started: Some(Instant::now()) }
    }

    /// Record the elapsed time exactly once; dropping afterwards records nothing.
    pub fn observe_once(&mut self) {
        if let Some(started) = self.started.take() {
            self.histogram.observe(started.elapsed().as_secs_f64());
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.observe_once();
    }
}

// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Internal metric handle types.

use prometheus::{
    Counter, CounterVec, Gauge, GaugeVec, Histogram, HistogramVec, IntCounter, IntCounterVec,
    IntGauge, IntGaugeVec,
};

#[derive(Clone)]
pub(crate) enum MetricHandle {
    Counter(IntCounter),
    Gauge(IntGauge),
    Histogram(Histogram),
    CounterVec(IntCounterVec),
    GaugeVec(IntGaugeVec),
    HistogramVec(HistogramVec),
    F64Counter(Counter),
    F64Gauge(Gauge),
    F64CounterVec(CounterVec),
    F64GaugeVec(GaugeVec),
}

#[allow(dead_code)]
impl MetricHandle {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            MetricHandle::Counter(_) => "counter",
            MetricHandle::Gauge(_) => "gauge",
            MetricHandle::Histogram(_) => "histogram",
            MetricHandle::CounterVec(_) => "counter_vec",
            MetricHandle::GaugeVec(_) => "gauge_vec",
            MetricHandle::HistogramVec(_) => "histogram_vec",
            MetricHandle::F64Counter(_) => "f64_counter",
            MetricHandle::F64Gauge(_) => "f64_gauge",
            MetricHandle::F64CounterVec(_) => "f64_counter_vec",
            MetricHandle::F64GaugeVec(_) => "f64_gauge_vec",
        }
    }

    pub(crate) fn as_collector(&self) -> Box<dyn prometheus::core::Collector> {
        match self {
            MetricHandle::Counter(c) => Box::new(c.clone()),
            MetricHandle::Gauge(g) => Box::new(g.clone()),
            MetricHandle::Histogram(h) => Box::new(h.clone()),
            MetricHandle::CounterVec(cv) => Box::new(cv.clone()),
            MetricHandle::GaugeVec(gv) => Box::new(gv.clone()),
            MetricHandle::HistogramVec(hv) => Box::new(hv.clone()),
            MetricHandle::F64Counter(c) => Box::new(c.clone()),
            MetricHandle::F64Gauge(g) => Box::new(g.clone()),
            MetricHandle::F64CounterVec(cv) => Box::new(cv.clone()),
            MetricHandle::F64GaugeVec(gv) => Box::new(gv.clone()),
        }
    }

    pub(crate) fn is_vec(&self) -> bool {
        matches!(
            self,
            MetricHandle::CounterVec(_)
                | MetricHandle::GaugeVec(_)
                | MetricHandle::HistogramVec(_)
                | MetricHandle::F64CounterVec(_)
                | MetricHandle::F64GaugeVec(_)
        )
    }
}

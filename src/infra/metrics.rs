use stratus_metrics::MetricLabelValue;
use stratus_metrics::ToMetricLabelValue;
use stratus_metrics::dec_executor_workers_busy;
use stratus_metrics::inc_executor_workers_busy;

use crate::eth::executor::pool_admission::GateLabel;

// -----------------------------------------------------------------------------
// Executor pool gate metric labels
// -----------------------------------------------------------------------------

impl ToMetricLabelValue for GateLabel {
    fn to_metric_label_value(&self) -> MetricLabelValue {
        (*self).into()
    }
}

impl From<GateLabel> for MetricLabelValue {
    fn from(value: GateLabel) -> Self {
        let label = match value {
            GateLabel::CallPresent => "call_present",
            GateLabel::CallPast => "call_past",
            GateLabel::Inspector => "inspector",
        };
        Self::Some(label.to_owned())
    }
}

// -----------------------------------------------------------------------------
// Executor pool busy workers gauge
// -----------------------------------------------------------------------------

/// Marks a worker of the given executor pool lane as busy by atomically incrementing the `executor_workers_busy` gauge.
/// Returns a guard that atomically decrements the gauge when dropped.
pub(crate) fn mark_executor_pool_busy(label: GateLabel) -> BusyGuard {
    inc_executor_workers_busy(1, label);
    BusyGuard(label)
}

/// Marks a worker of the given executor pool lane as free by atomically decrementing the `executor_workers_busy` gauge.
fn mark_executor_pool_free(label: GateLabel) {
    dec_executor_workers_busy(1, label);
}

/// Guard that marks an executor pool worker of a lane as free when dropped.
pub(crate) struct BusyGuard(GateLabel);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        mark_executor_pool_free(self.0);
    }
}

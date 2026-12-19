//! Optional startup phase-timing telemetry gated on `SHALE_STARTUP_TRACE=1`.
//!
//! When disabled (the default), [`StartupTracer`] stores `None` and every
//! [`StartupTracer::mark`] call is a single branch check with zero clock calls
//! or allocations. When enabled, each phase records an [`Instant`] from process
//! entry through the first rendered GPUI frame and emits a compact breakdown to
//! `stderr` after the first frame (and after `SHALE_BENCH_READY_FILE`, if set).

use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Environment variable that enables startup phase-timing telemetry when set to
/// a truthy value (`1`, `true`, `yes`, or `on`).
pub const SHALE_STARTUP_TRACE_ENV: &str = "SHALE_STARTUP_TRACE";

/// A single recorded startup phase with its step delta and cumulative duration.
#[derive(Debug, Clone, PartialEq)]
pub struct StartupPhaseSample {
    /// Static identifier of the startup milestone.
    pub phase: &'static str,
    /// Duration in milliseconds since the previous recorded milestone (or start).
    pub delta_ms: f64,
    /// Cumulative duration in milliseconds since [`StartupTracer`] creation.
    pub elapsed_ms: f64,
}

struct TraceInner {
    started_at: Instant,
    phases: Vec<(&'static str, Instant)>,
    emitted: bool,
}

/// Lightweight, cloneable recorder for cold-start phase timings.
#[derive(Clone)]
pub struct StartupTracer {
    inner: Option<Arc<Mutex<TraceInner>>>,
}

impl StartupTracer {
    /// Creates a tracer enabled iff `SHALE_STARTUP_TRACE` is truthy in the environment.
    #[must_use]
    pub fn from_env() -> Self {
        if startup_trace_enabled_from_env() {
            Self::enabled()
        } else {
            Self::disabled()
        }
    }

    /// Creates an enabled tracer anchored to `Instant::now()`.
    #[must_use]
    pub fn enabled() -> Self {
        Self::enabled_at(Instant::now())
    }

    /// Creates an enabled tracer anchored to an explicit start instant.
    #[must_use]
    pub fn enabled_at(started_at: Instant) -> Self {
        Self {
            inner: Some(Arc::new(Mutex::new(TraceInner {
                started_at,
                phases: Vec::with_capacity(12),
                emitted: false,
            }))),
        }
    }

    /// Creates a no-op disabled tracer with zero runtime overhead.
    #[must_use]
    pub const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Returns `true` when startup phase tracing is active.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Records a named startup milestone at `Instant::now()`.
    pub fn mark(&self, phase: &'static str) {
        let Some(inner) = &self.inner else {
            return;
        };
        let now = Instant::now();
        if let Ok(mut guard) = inner.lock() {
            guard.phases.push((phase, now));
        }
    }

    /// Records a named startup milestone at an explicit timestamp (useful for deterministic tests).
    pub fn mark_at(&self, phase: &'static str, at: Instant) {
        let Some(inner) = &self.inner else {
            return;
        };
        if let Ok(mut guard) = inner.lock() {
            guard.phases.push((phase, at));
        }
    }

    /// Returns all recorded phases with their step deltas and cumulative durations.
    #[must_use]
    pub fn phases(&self) -> Vec<StartupPhaseSample> {
        let Some(inner) = &self.inner else {
            return Vec::new();
        };
        let Ok(guard) = inner.lock() else {
            return Vec::new();
        };
        let mut prev = guard.started_at;
        guard
            .phases
            .iter()
            .map(|&(phase, at)| {
                let delta_ms = at.saturating_duration_since(prev).as_secs_f64() * 1000.0;
                let elapsed_ms =
                    at.saturating_duration_since(guard.started_at).as_secs_f64() * 1000.0;
                prev = at;
                StartupPhaseSample {
                    phase,
                    delta_ms,
                    elapsed_ms,
                }
            })
            .collect()
    }

    /// Formats the recorded phase timings into a concise diagnostic line.
    ///
    /// Returns `None` when the tracer is disabled or no phases were recorded.
    #[must_use]
    pub fn format_report(&self) -> Option<String> {
        let samples = self.phases();
        let total_ms = samples.last()?.elapsed_ms;
        let mut out = format!("[shale-startup] total={total_ms:.2}ms |");
        for sample in &samples {
            use std::fmt::Write as _;
            let _ = write!(out, " {}={:.2}ms", sample.phase, sample.delta_ms);
        }
        Some(out)
    }

    /// Emits the formatted startup report to `stderr` at most once.
    pub fn emit_stderr(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        {
            let Ok(mut guard) = inner.lock() else {
                return;
            };
            if guard.emitted {
                return;
            }
            guard.emitted = true;
        }
        if let Some(report) = self.format_report() {
            eprintln!("{report}");
        }
    }
}

/// Parses an environment variable value to determine whether startup tracing is enabled.
#[must_use]
pub fn startup_trace_enabled_from_value(value: Option<&OsStr>) -> bool {
    let Some(raw) = value.and_then(OsStr::to_str) else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Returns whether `SHALE_STARTUP_TRACE` is currently enabled in the process environment.
#[must_use]
pub fn startup_trace_enabled_from_env() -> bool {
    startup_trace_enabled_from_value(std::env::var_os(SHALE_STARTUP_TRACE_ENV).as_deref())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::time::Duration;

    use super::*;

    #[test]
    fn env_parser_accepts_truthy_and_rejects_falsy_values() {
        for truthy in ["1", "true", "TRUE", " yes ", "On"] {
            let v = OsString::from(truthy);
            assert!(
                startup_trace_enabled_from_value(Some(v.as_os_str())),
                "expected {truthy:?} to enable startup trace"
            );
        }
        for falsy in ["", "0", "false", "no", "off", "random"] {
            let v = OsString::from(falsy);
            assert!(
                !startup_trace_enabled_from_value(Some(v.as_os_str())),
                "expected {falsy:?} to keep startup trace disabled"
            );
        }
        assert!(!startup_trace_enabled_from_value(None));
    }

    #[test]
    fn disabled_tracer_records_nothing_and_produces_no_report() {
        let tracer = StartupTracer::disabled();
        assert!(!tracer.is_enabled());
        tracer.mark("store_open");
        tracer.mark("first_frame_ready");
        assert!(tracer.phases().is_empty());
        assert!(tracer.format_report().is_none());
    }

    #[test]
    fn enabled_tracer_records_phase_deltas_and_cumulative_totals() {
        let t0 = Instant::now();
        let tracer = StartupTracer::enabled_at(t0);
        assert!(tracer.is_enabled());

        tracer.mark_at("store_open", t0 + Duration::from_millis(12));
        tracer.mark_at("gpui_kit_init", t0 + Duration::from_millis(37));
        tracer.mark_at("first_frame_ready", t0 + Duration::from_millis(112));

        let phases = tracer.phases();
        assert_eq!(phases.len(), 3);
        assert_eq!(phases[0].phase, "store_open");
        assert!((phases[0].delta_ms - 12.0).abs() < 0.01);
        assert!((phases[0].elapsed_ms - 12.0).abs() < 0.01);

        assert_eq!(phases[1].phase, "gpui_kit_init");
        assert!((phases[1].delta_ms - 25.0).abs() < 0.01);
        assert!((phases[1].elapsed_ms - 37.0).abs() < 0.01);

        assert_eq!(phases[2].phase, "first_frame_ready");
        assert!((phases[2].delta_ms - 75.0).abs() < 0.01);
        assert!((phases[2].elapsed_ms - 112.0).abs() < 0.01);

        let report = tracer.format_report().expect("formatted report");
        assert_eq!(
            report,
            "[shale-startup] total=112.00ms | store_open=12.00ms gpui_kit_init=25.00ms first_frame_ready=75.00ms"
        );
    }
}

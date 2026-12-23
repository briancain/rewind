//! Per-step results and the overall run report. Pure: recording a step and deciding pass/fail does
//! no I/O, so the aggregation logic is unit-tested. The metrics emitter and `main` consume this.

use std::time::Duration;

/// The outcome of a single canary step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub name: String,
    pub ok: bool,
    /// Not run because something it needs is missing (the reason is in `detail`). A skipped step
    /// neither passes nor fails the run.
    pub skipped: bool,
    pub latency_ms: u128,
    /// Failure detail (the assertion error) or why the step was skipped.
    pub detail: Option<String>,
}

/// The result of a whole tier run (shallow or deep).
#[derive(Debug, Clone)]
pub struct RunReport {
    pub tier: String,
    pub steps: Vec<StepResult>,
}

impl RunReport {
    pub fn new(tier: impl Into<String>) -> Self {
        Self {
            tier: tier.into(),
            steps: Vec::new(),
        }
    }

    /// Record a completed step from its name, elapsed time, and result.
    pub fn record(
        &mut self,
        name: impl Into<String>,
        latency: Duration,
        result: Result<(), String>,
    ) {
        let (ok, detail) = match result {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        self.steps.push(StepResult {
            name: name.into(),
            ok,
            skipped: false,
            latency_ms: latency.as_millis(),
            detail,
        });
    }

    /// Record a step that didn't run, and why.
    pub fn skip(&mut self, name: impl Into<String>, reason: impl Into<String>) {
        self.steps.push(StepResult {
            name: name.into(),
            ok: false,
            skipped: true,
            latency_ms: 0,
            detail: Some(reason.into()),
        });
    }

    /// True iff every step that ran passed.
    pub fn passed(&self) -> bool {
        self.steps.iter().all(|s| s.ok || s.skipped)
    }

    /// The first failure detail, if any (handy for a concise top-line error).
    pub fn first_failure(&self) -> Option<&StepResult> {
        self.steps.iter().find(|s| !s.ok && !s.skipped)
    }

    /// A multi-line, human-readable summary of every step.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        for s in &self.steps {
            let mark = if s.skipped {
                "SKIP"
            } else if s.ok {
                "PASS"
            } else {
                "FAIL"
            };
            out.push_str(&format!("[{}] {} ({} ms)", mark, s.name, s.latency_ms));
            if let Some(d) = &s.detail {
                out.push_str(&format!(" -- {d}"));
            }
            out.push('\n');
        }
        let passed = self.steps.iter().filter(|s| s.ok).count();
        let skipped = self.steps.iter().filter(|s| s.skipped).count();
        out.push_str(&format!(
            "{} tier: {}/{} steps passed, {} skipped -> {}",
            self.tier,
            passed,
            self.steps.len() - skipped,
            skipped,
            if self.passed() { "SUCCESS" } else { "FAILURE" }
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_report_passes_vacuously() {
        let r = RunReport::new("shallow");
        assert!(r.passed());
        assert!(r.first_failure().is_none());
    }

    #[test]
    fn records_pass_and_fail() {
        let mut r = RunReport::new("deep");
        r.record("login", Duration::from_millis(12), Ok(()));
        r.record("delete", Duration::from_millis(34), Err("boom".to_string()));
        assert!(!r.passed());
        assert_eq!(r.steps.len(), 2);
        assert!(r.steps[0].ok);
        assert!(!r.steps[1].ok);
        assert_eq!(r.first_failure().unwrap().name, "delete");
        assert_eq!(r.first_failure().unwrap().detail.as_deref(), Some("boom"));
    }

    #[test]
    fn passes_when_all_steps_ok() {
        let mut r = RunReport::new("shallow");
        r.record("a", Duration::from_millis(1), Ok(()));
        r.record("b", Duration::from_millis(2), Ok(()));
        assert!(r.passed());
    }

    #[test]
    fn summary_contains_counts_and_outcome() {
        let mut r = RunReport::new("deep");
        r.record("ok-step", Duration::from_millis(1), Ok(()));
        r.record("bad-step", Duration::from_millis(2), Err("nope".into()));
        let s = r.summary();
        assert!(s.contains("[PASS] ok-step"));
        assert!(s.contains("[FAIL] bad-step"));
        assert!(s.contains("-- nope"));
        assert!(s.contains("1/2 steps passed, 0 skipped"));
        assert!(s.contains("FAILURE"));
    }

    #[test]
    fn a_skipped_step_neither_passes_nor_fails() {
        let mut r = RunReport::new("shallow");
        r.record("a", Duration::from_millis(1), Ok(()));
        r.skip("b", "no fixture");
        assert!(r.passed());
        assert!(r.first_failure().is_none());
        let s = r.summary();
        assert!(s.contains("[SKIP] b (0 ms) -- no fixture"));
        assert!(s.contains("1/1 steps passed, 1 skipped -> SUCCESS"));
        r.record("c", Duration::from_millis(1), Err("x".into()));
        assert!(!r.passed());
        assert_eq!(r.first_failure().unwrap().name, "c");
    }
}

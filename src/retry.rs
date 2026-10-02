//! Bounded retries for patch I/O. Dataset safety errors never retry.
use crate::state_store::TaskLedger;
use std::{fmt, thread, time::Duration};

#[derive(Debug)]
pub(crate) struct PatchError {
    message: String,
    retryable: bool,
}
impl PatchError {
    pub(crate) fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
    pub(crate) fn io(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
    fn code(&self) -> &'static str {
        if self.retryable {
            "PATCH_IO_FAILED"
        } else {
            "DATASET_FATAL"
        }
    }
}
impl From<String> for PatchError {
    fn from(message: String) -> Self {
        Self::io(message)
    }
}
impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message)
    }
}

pub(crate) fn patch<T>(
    max_retries: u32,
    retry_delay_ms: u64,
    patch_id: &str,
    ledger: Option<&TaskLedger>,
    mut operation: impl FnMut(u32) -> Result<(T, bool), PatchError>,
) -> Result<T, String> {
    for attempt in 1..=max_retries + 1 {
        let result = tracing::error_span!("attempt", attempt).in_scope(|| {
            if let Some(ledger) = ledger {
                ledger
                    .begin_attempt(patch_id, attempt)
                    .map_err(PatchError::fatal)?;
            }
            let result = operation(attempt);
            if let Some(ledger) = ledger {
                let outcome = match &result {
                    Ok((_, skipped)) => Ok(*skipped),
                    Err(e) => Err((e.code(), e.message.as_str())),
                };
                ledger
                    .finish_attempt(patch_id, attempt, outcome)
                    .map_err(PatchError::fatal)?;
            }
            let outcome = match &result {
                Ok((_, true)) => "skipped",
                Ok((_, false)) => "completed",
                Err(e) if e.retryable => "io_error",
                Err(_) => "fatal",
            };
            crate::logging::patch_attempt(outcome);
            result
        });
        match result {
            Ok((value, _)) => return Ok(value),
            Err(error) if error.retryable && attempt <= max_retries => {
                tracing::warn!(error_code="PATCH_IO_RETRY",attempt,%error,retry_delay_ms,"patch I/O attempt failed; retrying");
                thread::sleep(Duration::from_millis(retry_delay_ms));
            }
            Err(error) => {
                tracing::error!(error_code=if error.retryable {"PATCH_IO_EXHAUSTED"}else{"DATASET_FATAL"},attempt,%error,"patch execution failed");
                return Err(error.to_string());
            }
        }
    }
    unreachable!("nonempty attempt range")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_transient_io_but_limits_permanent_errors_and_never_retries_fatal() {
        let mut calls = 0;
        let result = patch(2, 0, "patch", None, |_| {
            calls += 1;
            if calls < 3 {
                Err(PatchError::io("temporary read failure"))
            } else {
                Ok((42, false))
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 3);
        calls = 0;
        let failed = patch::<()>(2, 0, "patch", None, |_| {
            calls += 1;
            Err(PatchError::io("persistent write failure"))
        });
        assert!(failed.unwrap_err().contains("PATCH_IO_FAILED"));
        assert_eq!(calls, 3);
        calls = 0;
        let failed = patch::<()>(8, 0, "patch", None, |_| {
            calls += 1;
            Err(PatchError::fatal("invalid frozen split"))
        });
        assert!(failed.unwrap_err().contains("DATASET_FATAL"));
        assert_eq!(calls, 1);
    }
}

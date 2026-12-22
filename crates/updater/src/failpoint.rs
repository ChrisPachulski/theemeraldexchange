//! Deterministic crash injection.
//!
//! Every step of an update that touches disk calls [`FailPoints::hit`] with a
//! stable name. In production the hook is empty and the call is a no-op. Tests
//! arm it to "crash" at the n-th hit: the call returns [`Error::Crash`], which
//! the engine and the drivers propagate without running ANY cleanup — the same
//! on-disk result as a `kill -9` at that instant. A fresh `Updater` over the
//! same directories then has to recover.

use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

#[derive(Default)]
struct Inner {
    seen: Vec<String>,
    crash_at: Option<usize>,
}

/// Shared between the engine and its driver. Cloning shares the counter.
#[derive(Clone, Default)]
pub struct FailPoints {
    inner: Option<Arc<Mutex<Inner>>>,
}

impl FailPoints {
    /// Disabled: every `hit` is a no-op. The production default.
    pub fn none() -> Self {
        Self::default()
    }

    /// Records every point reached, never crashes.
    pub fn recording() -> Self {
        Self {
            inner: Some(Arc::new(Mutex::new(Inner::default()))),
        }
    }

    /// Crashes at the `n`-th hit (0-based), recording up to it.
    pub fn crash_at(n: usize) -> Self {
        Self {
            inner: Some(Arc::new(Mutex::new(Inner {
                seen: Vec::new(),
                crash_at: Some(n),
            }))),
        }
    }

    /// Names of the points reached so far, in order.
    pub fn seen(&self) -> Vec<String> {
        match &self.inner {
            Some(i) => i.lock().expect("failpoint lock").seen.clone(),
            None => Vec::new(),
        }
    }

    /// Called by the engine/drivers between every two durable steps.
    pub fn hit(&self, name: &str) -> Result<()> {
        let Some(inner) = &self.inner else {
            return Ok(());
        };
        let mut g = inner.lock().expect("failpoint lock");
        let idx = g.seen.len();
        g.seen.push(name.to_string());
        if g.crash_at == Some(idx) {
            return Err(Error::Crash(name.to_string()));
        }
        Ok(())
    }
}

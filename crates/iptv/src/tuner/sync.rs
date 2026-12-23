//! A mutex that a panic does not poison.
//!
//! What the tuner locks guard (a ring, lists of leases) is consistent between
//! statements, and is shared by every viewer and recording: one bug in one
//! task must not take the tuners away from all of them until a restart. So the
//! next one to lock simply goes on. `lock` keeps the shape of the standard one.

use std::convert::Infallible;
use std::sync::{MutexGuard, PoisonError};

#[derive(Debug, Default)]
pub struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Mutex(std::sync::Mutex::new(value))
    }

    pub fn lock(&self) -> Result<MutexGuard<'_, T>, Infallible> {
        Ok(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
